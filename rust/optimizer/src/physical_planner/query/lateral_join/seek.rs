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

//! A join to a caller can run after a local parameterized lookup. Keep
//! its equality outside the lookup, and evaluate the local search key once
//! per driving tuple instead of repeating the product for each caller.
use physical_plan::OperatorKind;
use super::super::{access, input, outer_node, ColumnOrigin, LogicalPlan, PhysicalExprBuilder, PlanCatalog};
use super::*;
use physical_plan::{IndexNestedLoopJoin, IndexProbe};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::{ColumnDesc, SqlType};
use std::collections::BTreeMap;

pub(in super::super) struct Request {
    value: Expr,
    key: Expr,
    column: u64,
    check: Predicate,
}

fn join<'a, 's>(
    n: &'a LogicalPlan<'s>,
) -> Option<(&'a LogicalPlan<'s>, &'a LogicalPlan<'s>, &'a [Predicate])> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = n
    else {
        return None;
    };
    on_probes.is_empty().then_some((left, right, conditions))
}

fn equality(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), e) if v.relation.0 == 2 => Some((left, e)),
        (e, Expr::Column(ColumnRef::Column(v))) if v.relation.0 == 2 => Some((right, e)),
        _ => None,
    }
}

pub(in super::super) fn request(n: &LogicalPlan<'_>) -> Option<Request> {
    let (caller, arm, []) = join(n)? else {
        return None;
    };
    if !shape::scan_at(caller, 0) {
        return None;
    }
    let LogicalPlan::Inline {
        lateral: true,
        input,
        row_presence: false,
        ..
    } = arm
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
    if !final_outputs.is_empty()
        || !columns
            .iter()
            .all(|t| matches!(t.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return None;
    }
    let LogicalPlan::Filter { input, predicates } = input.as_ref() else {
        return None;
    };
    let [lookup] = predicates.as_slice() else {
        return None;
    };
    let (l, r, on) = join(input)?;
    let (driver, single, seek, check) = if let [test] = on {
        let (driver, single, []) = join(l)? else {
            return None;
        };
        (driver, single, r, test)
    } else {
        let (single, seek, [test]) = join(r)? else {
            return None;
        };
        if !on.is_empty() {
            return None;
        }
        (l, single, seek, test)
    };
    if !shape::scan_at(driver, 0) || !shape::scan_at(seek, 2) {
        return None;
    }
    let (_, external) = equality(check)?;
    if !matches!(external,Expr::OuterColumn{levels:1,value:ColumnRef::Column(v)} if v.relation.0==0)
    {
        return None;
    }
    let LogicalPlan::Inline {
        input,
        lateral: true,
        row_presence: false,
        ..
    } = single
    else {
        return None;
    };
    let input = match input.as_ref() {
        LogicalPlan::Limit { limit, input } if limit.offset == 0 && limit.count.is_none() => {
            input.as_ref()
        }
        n => n,
    };
    let LogicalPlan::Project {
        columns,
        input,
        final_outputs,
        ..
    } = input
    else {
        return None;
    };
    let [item] = columns.as_slice() else {
        return None;
    };
    let Expr::OuterColumn {
        levels: 1,
        value: ColumnRef::Column(v),
    } = &item.expression
    else {
        return None;
    };
    if !matches!(**input, LogicalPlan::OneRow) || !final_outputs.is_empty() || v.relation.0 != 0 {
        return None;
    }
    let value = Expr::Column(ColumnRef::Column(v.clone()));
    let (Expr::Column(ColumnRef::Column(index)), expr) = equality(lookup)? else {
        return None;
    };
    if !index.column_type.sql_type.is_signed_integer()
        || expr.sql_type()? != index.column_type.sql_type
        || expr.references_outer()
        || expr.uses_parameter()
        || !expr.is_immutable()
        || expr.contains_set_returning_call()
    {
        return None;
    }
    let mut key = expr.clone();
    let mut valid = true;
    let mut used = false;
    key.substitute_columns(&mut |col, level| {
        if level == 0
            && col.relation.0 == 1
            && matches!(col.identity,query::ColumnIdentity::Output(i) if i.0==0)
        {
            used = true;
            Some(value.clone())
        } else {
            valid &= level == 0 && col.relation.0 == 0;
            None
        }
    });
    if !valid || !used {
        return None;
    }
    let mut check = check.clone();
    check.substitute_columns(&mut |mut v, level| {
        if level == 1 {
            v.relation = RelationIndex(3);
            Some(Expr::Column(ColumnRef::Column(v)))
        } else {
            None
        }
    });
    Some(Request {
        value,
        key,
        column: index.catalog_id()?.0,
        check,
    })
}

fn condition<T, I>() -> JoinCondition<T, I> {
    JoinCondition {
        reuse: InnerReuse::Scan,
        predicates: Default::default(),
        output: JoinOutput::Matches,
        left_nulls: None,
        on_probes: vec![],
        lateral: false,
        parent_width: 0,
    }
}

pub(super) fn dependent<T, I>(outer: Node<T, I>, root: Node<T, I>, columns: Vec<ColumnDesc>) -> Node<T, I> {
    let mut bind = condition();
    bind.lateral = true;
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        })),
        condition: bind,
        method: JoinMethod::NestedLoop { probe: None },
    })
}

impl Request {
    pub(in super::super) fn build<C: PlanCatalog>(
        self,
        node: LogicalPlan<'_>,
        catalog: &mut C,
        params: &mut BTreeMap<usize, SqlType>,
    ) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
        let LogicalPlan::Join {
            left: outer, right, ..
        } = node
        else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Inline {
            input: arm,
            schema,
            name,
            alias,
            ..
        } = *right
        else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Project {
            input: source,
            columns,
            ..
        } = *arm
        else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Filter { input: source, .. } = *source else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Join { left, right, .. } = *source else {
            return Err(Unsupported.into());
        };
        let (driver, probe) = match (*left, *right) {
            (LogicalPlan::Join { left, .. }, probe) => (left, Box::new(probe)),
            (driver, LogicalPlan::Join { right, .. }) => (Box::new(driver), right),
            _ => return Err(Unsupported.into()),
        };
        let caller = input(*outer, &[], &[], &[], catalog, params)?;
        let scan = input(*driver, &[], &[], &[], catalog, params)?;
        let target = input(*probe, &[], &[], &[], catalog, params)?;
        let mut probe_columns = vec![];
        target.append_columns(&mut probe_columns)?;
        let Inner::Table(table) = target.source else {
            return Err(Unsupported.into());
        };
        let index = catalog
            .covering_index(&table, &[self.column], &[self.column])?
            .filter(|p| p.positions == [0]);
        let column = target
            .slots
            .iter()
            .position(|id| *id == self.column)
            .ok_or(Unsupported)?;
        let mut bindings = PhysicalExprBuilder::join(vec![&scan.slots]);
        let forward = bindings.expression(&self.value)?;
        let computed = bindings.expression(&self.key)?;
        let ty = computed.result_type().clone();
        let mut layout = vec![
            ColumnDesc::new(forward.result_type().clone(), true),
            ColumnDesc::new(ty.clone(), true),
        ];
        let one = Node::draft(OperatorKind::Projection {
            input: Box::new(Node::draft(OperatorKind::BindOuter {
                input: Box::new(Node::draft(OperatorKind::OneRow)),
            })),
            expressions: Projection::from_items(
                vec![
                    Item::Forward(forward.input_slot().ok_or(Unsupported)?),
                    Item::Compute {
                        expr: computed,
                        result_type: ty.clone(),
                    },
                ],
                0,
            ),
        });
        let driver = outer_node(scan.source);
        let mut match_key = condition();
        let offset = if index.is_some() { 0 } else { scan.slots.len() };
        let key = InputSlot(offset + 1);
        let equality = Kind::NativeCompare(
            query::Comparison::Eq,
            None,
            PhysicalExpr::input(key, ty),
            PhysicalExpr::input(
                InputSlot(offset + 2 + column),
                probe_columns[column].sql_type.clone(),
            ),
        );
        match_key.predicates.push_predicate(
            PhysicalExpr::try_new(equality, sql_types::Oid::BOOL.sql_type())
                .map_err(|_| Unsupported)?,
        );
        let branch = if let Some(index) = index {
            layout.extend(probe_columns);
            let lookup = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
                outer: Box::new(one),
                inner: IndexProbe {
                    table,
                    index: index.storage,
                },
                outer_slot: key,
                condition: match_key,
                suffix: None,
            }));
            dependent(driver, lookup, layout)
        } else {
            Node::draft(OperatorKind::Join {
                outer: Box::new(dependent(driver, one, layout)),
                inner: Inner::Table(table),
                condition: match_key,
                method: if catalog.join_methods().hash {
                    JoinMethod::Hash {
                        outer: vec![key],
                        inner: InputSlot(column),
                    }
                } else {
                    JoinMethod::NestedLoop { probe: None }
                },
            })
        };
        let mut bindings = PhysicalExprBuilder::join(vec![&scan.slots, &[1, 2], &target.slots, &caller.slots]);
        let mut on = condition();
        on.predicates.push_predicate(bindings.predicate(&self.check)?);
        on.reuse = InnerReuse::Materialize;
        let root = Node::draft(OperatorKind::Join {
            outer: Box::new(branch),
            inner: caller.source,
            condition: on,
            method: JoinMethod::NestedLoop { probe: None },
        });
        let start = scan.slots.len() + 2 + target.slots.len();
        let mut items = (start..start + caller.slots.len())
            .map(|i| Item::Forward(InputSlot(i)))
            .collect::<Vec<_>>();
        for field in &columns {
            items.push(Item::Forward(
                bindings
                    .expression(&field.expression)?
                    .input_slot()
                    .ok_or(Unsupported)?,
            ));
        }
        let slots = vec![caller.slots, (1..=columns.len() as u64).collect()];
        let origin = ColumnOrigin {
            schema,
            alias,
            table: name,
            ..Default::default()
        };
        Ok((
            Node::draft(OperatorKind::Projection {
                input: Box::new(root),
                expressions: Projection::from_items(items, 0),
            }),
            slots,
            vec![caller.origin, origin],
        ))
    }
}
