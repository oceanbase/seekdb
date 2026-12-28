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

//! Plan the projected inputs of a positive membership test over
//! independent left-join branches in declaration order.
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate};
pub struct BranchPlan {
    pub indexes: Vec<Option<sql_types::Oid>>,
    pub merge: bool,
    pub fields: Vec<Vec<u64>>,
    pub result: (usize, u64),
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
fn inspect(node: &LogicalOperator<'_>, fields: &mut Vec<Vec<u64>>) -> Option<()> {
    match node {
        scan if super::scan_at(scan, fields.len()) => {
            fields.push(vec![]);
        }
        LogicalOperator::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
            ..
        } if on_probes.is_empty() => {
            let [
                Predicate::Compare {
                    operator,
                    left: a,
                    right: b,
                    ..
                },
            ] = conditions.as_slice()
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

fn request(plan: &LogicalOperator<'_>) -> Option<BranchPlan> {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = plan
    else {
        return None;
    };
    let LogicalOperator::Project {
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
    let LogicalOperator::Filter { input, predicates } = input.as_ref() else {
        return None;
    };
    let LogicalOperator::Join { left, right, .. } = input.as_ref() else {
        return None;
    };
    if !final_outputs.is_empty()
        || !matches!(**left, LogicalOperator::Join { .. })
        || !matches!(**right, LogicalOperator::Join { .. })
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
    Some(BranchPlan {
        fields,
        result,
        indexes: Vec::new(),
        merge: false,
    })
}

fn choose(plan: &LogicalOperator<'_>, test: &crate::SubqueryTest) -> Option<BranchPlan> {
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

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    test: &crate::SubqueryTest,
) -> Result<Option<BranchPlan>, C::Error> {
    let Some(mut plan) = choose(node, test) else {
        return Ok(None);
    };
    fn bind<C: Statistics>(
        catalog: &mut C,
        node: &LogicalOperator<'_>,
        plan: &mut BranchPlan,
    ) -> Result<(), C::Error> {
        use LogicalOperator::*;
        match node {
            Inline { input, .. } | Project { input, .. } | Filter { input, .. } => {
                bind(catalog, input, plan)
            }
            Join { left, right, .. } => {
                bind(catalog, left, plan)?;
                bind(catalog, right, plan)
            }
            Scan {
                table, relation, ..
            } if relation.0 == plan.indexes.len() => {
                let fields = plan.fields.get(relation.0).ok_or(crate::Unsupported)?;
                let keys = fields.get(..1).ok_or(crate::Unsupported)?;
                catalog.prepare_access(table, &[])?;
                let path = catalog
                    .ordered_access(table, keys, fields, true)?
                    .filter(|index| !index.fetch_heap && index.positions == [0]);
                plan.indexes.push(path.map(|index| index.index));
                Ok(())
            }
            _ => Err(crate::Unsupported.into()),
        }
    }
    bind(catalog, node, &mut plan)?;
    // A two-table leftmost branch projects its join columns first. Only
    // this branch can deliver its order to the membership probe.
    plan.merge =
        catalog.join_methods().merge && matches!(plan.indexes.as_slice(), [Some(_), Some(_), ..]);
    Ok(Some(plan))
}
