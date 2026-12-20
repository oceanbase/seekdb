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

//! Parameterize each UNION ALL arm with the other input of an inner join.
//! Keep the original column order at the output of the reversed loop.
use super::{Input, LogicalPlan, PlanCatalog};
use executor::plan::{
    IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalNode as Node,
    PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, SetBranchExecution};
use scalar::InputSlot;
use sql_types::{query::SetOperator, ColumnDesc, RowLayout};

pub(super) struct Request {
    outer_id: u64,
    keys: Vec<Expr>,
}

pub(super) fn request(node: &LogicalPlan<'_>) -> Option<Request> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        exists,
        lock: None,
    } = node
    else {
        return None;
    };
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = &**right
    else {
        return None;
    };
    if !exists.is_empty() || table.sampling.is_some() || table.index_hints.is_some() {
        return None;
    }
    let [Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return None;
    };
    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (key, outer) = match (a, b) {
        (Expr::Column(ColumnRef::Column(v)), expr) if v.relation.0 == 1 => (expr, v),
        (expr, Expr::Column(ColumnRef::Column(v))) if v.relation.0 == 1 => (expr, v),
        _ => return None,
    };
    let ty = key.try_return_type()?;
    if !ty.is_signed_integer() || outer.column_type.sql_type.oid() != ty.oid() {
        return None;
    }
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = &**left
    else {
        return None;
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return None;
    };
    let LogicalPlan::Set {
        operator: SetOperator::UnionAll,
        branches,
    } = &**input
    else {
        return None;
    };
    let mut keys = Vec::new();
    for (branch, state) in branches {
        if *state != SetBranchExecution::Read {
            return None;
        }
        let LogicalPlan::Project { input, columns, .. } = branch else {
            return None;
        };
        let LogicalPlan::Scan {
            table, lock: None, ..
        } = &**input
        else {
            return None;
        };
        if table.sampling.is_some()
            || table.index_hints.is_some()
            || columns
                .iter()
                .any(|c| !matches!(c.expression, Expr::Column(_)))
        {
            return None;
        }
        let mut valid = true;
        let mut used = false;
        let mut local = key.clone();
        local.substitute_columns(&mut |var, level| {
            let ColumnIdentity::Output(index) = var.identity else {
                valid = false;
                return None;
            };
            valid &= level == 0 && var.relation.0 == 0 && index.0 < columns.len();
            used = true;
            Some(columns.get(index.0)?.expression.clone())
        });
        if !valid || !used {
            return None;
        }
        keys.push(local);
    }
    Some(Request {
        outer_id: outer.catalog_id()?.0,
        keys,
    })
}

impl Request {
    pub(super) fn bind<C: PlanCatalog>(
        &self,
        root: &mut Node<C::Table, C::Index>,
        outer: &Input<C::Table, C::Index>,
        catalog: &C,
    ) -> Result<bool, C::Error> {
        if !matches!(outer.source, Inner::Table(_)) {
            return Ok(false);
        }
        let Some(slot) = outer.slots.iter().position(|&id| id == self.outer_id) else {
            return Ok(false);
        };
        let Node::Append { children } = root else {
            return Ok(false);
        };
        if children.len() != self.keys.len() {
            return Ok(false);
        }
        let mut paths = Vec::new();
        for (node, expr) in children.iter_mut().zip(&self.keys) {
            let scan = match node {
                Node::Projection { input, .. } => &mut **input,
                other => other,
            };
            let Node::Scan { table, access } = scan else {
                return Ok(false);
            };
            if !matches!(
                access,
                ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
            ) {
                return Ok(false);
            }
            let Some(index) = catalog.parameter_index(table, expr)? else {
                return Ok(false);
            };
            paths.push((access, index));
        }
        // No partial rewrites when even one arm needs the original join.
        for (path, index) in paths {
            *path = ScanAccess::Secondary {
                index,
                key: IndexSearch::Outer(InputSlot(slot)),
            };
        }
        Ok(true)
    }
}

pub(super) fn reverse<T, I>(
    input: Node<T, I>,
    source: Inner<T, I>,
    output: Vec<ColumnDesc>,
    outer_width: usize,
) -> Node<T, I> {
    let width = outer_width + output.len();
    let join = Node::Join {
        outer: Box::new(super::outer_node(source)),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: input,
            output: RowLayout::new(output),
        })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            exists: Vec::new(),
            predicates: Vec::new(),
            output: JoinOutput::Matches,
            left_nulls: None,
            lateral: true,
            parent_width: 0,
        },
    };
    let items = (outer_width..width)
        .chain(0..outer_width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::Projection {
        input: Box::new(join),
        expressions: Projection::Expressions {
            items,
            memo_slots: 0,
        },
    }
}
