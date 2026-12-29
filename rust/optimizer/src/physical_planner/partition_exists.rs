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

//! Select a partitioned DELETE semi join. Only a NULL test on the
//! target may escape EXISTS. Local LATERAL references stay one level
//! below its input and its LIMIT remains effective even for LIMIT 0.
use crate::{LogicalOperator, ScalarProbe, Statistics};
use query::{ColumnRef, Expr, JoinKind, Predicate, SubqueryKind};

pub struct DeleteProbe {
    pub leaves: Vec<usize>,
    pub predicate: Predicate,
}

fn plain_scan(node: &LogicalOperator<'_>) -> bool {
    crate::logical_plan::logical_scan(node).is_some()
}

fn independent(node: &LogicalOperator<'_>) -> bool {
    use LogicalOperator::*;
    if plain_scan(node) {
        return true;
    }
    let Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return false;
    };
    if !plain_scan(left) || !conditions.is_empty() || !on_probes.is_empty() {
        return false;
    }
    let Inline {
        input,
        lateral: true,
        common_table: false,
        view: None,
        ..
    } = right.as_ref()
    else {
        return false;
    };
    let projection = match input.as_ref() {
        Limit { input, .. } => input.as_ref(),
        node => node,
    };
    let Project { input, columns, .. } = projection else {
        return false;
    };
    // The lateral result is unused. Do not remove effects, restrictions
    // or references that would still depend on the DELETE target.
    plain_scan(input)
        && columns.iter().all(|field| {
            matches!(
                &field.expression,
                Expr::Column(ColumnRef::Column(_))
                    | Expr::OuterColumn {
                        levels: 1,
                        value: ColumnRef::Column(_)
                    }
                    | Expr::SignedInteger { .. }
                    | Expr::Boolean(_)
                    | Expr::Null
            )
        })
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    root: &LogicalOperator<'_>,
) -> Result<Option<DeleteProbe>, C::Error> {
    use LogicalOperator::*;
    let Project { input, columns, .. } = root else {
        return Ok(None);
    };
    if !catalog.join_methods().nested_loop || !columns.iter().all(|column|
        matches!(&column.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)) {
        return Ok(None)
    }
    let ScalarApply { outer, probes, .. } = input.as_ref() else {
        return Ok(None);
    };
    let [(id, ScalarProbe::Rows(probe))] = probes.as_slice() else {
        return Ok(None);
    };
    let Filter { input, predicates } = outer.as_ref() else {
        return Ok(None);
    };
    let Scan {
        table, lock: None, ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    if !plain_scan(input)
        || !matches!(predicates.as_slice(),[Predicate::Exists{query:Expr::Subquery{index,..},negated:false}] if index==id)
        || probe.kind != SubqueryKind::Set
        || !probe.children.is_empty()
        || !probe.order.is_empty()
        || probe.limit.count.is_some()
        || probe.limit.offset != 0
        || !independent(&probe.input)
    {
        return Ok(None);
    }
    let [
        Predicate::NullTest {
            row_width: None,
            operand:
                Expr::OuterColumn {
                    levels: 1,
                    value: ColumnRef::Column(var),
                },
            negated: false,
        },
    ] = probe.predicates.as_slice()
    else {
        return Ok(None);
    };
    if var.relation.0 != 0 || var.catalog_id().is_none() {
        return Ok(None);
    }
    let operand = Expr::Column(ColumnRef::Column(var.clone()));
    catalog.prepare_access(table, &[])?;
    let leaves = catalog.null_partitions(table, &operand)?;
    Ok((!leaves.is_empty()).then_some(DeleteProbe {
        leaves,
        predicate: Predicate::NullTest {
            row_width: None,
            operand,
            negated: false,
        },
    }))
}
