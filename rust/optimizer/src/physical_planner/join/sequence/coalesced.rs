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

use crate::{LogicalOperator, ScanBinding, Statistics, access, logical_plan::logical_scan};
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::Oid;

// A restriction on the completed left input can also supply a constant
// for a later equality scan. It cannot be pushed below the first LEFT
// JOIN: there COALESCE still needs to see the null-extended row.
#[derive(Clone)]
pub struct Inherited {
    pub outer: u64,
    pub member: Option<Oid>,
    pub target: Option<Oid>,
    pub value: values::ScalarValue,
}
pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
) -> Result<Option<Inherited>, C::Error> {
    let Some((a, b, outer, member, target, value)) = proof(node, filters) else {
        return Ok(None);
    };
    catalog.prepare_access(a, &[])?;
    let member = catalog.bitmap_access(a, member)?;
    catalog.prepare_access(b, &[])?;
    let keys = [target];
    let target = catalog
        .ordered_access(b, &keys, &keys, true)?
        .filter(|p| p.positions == [0])
        .map(|p| p.index);
    Ok(Some(Inherited {
        outer,
        member,
        target,
        value,
    }))
}

fn proof<'a, 's>(
    node: &'a LogicalOperator<'s>,
    filters: &[Predicate],
) -> Option<(
    &'a ScanBinding<'s>,
    &'a ScanBinding<'s>,
    u64,
    u64,
    u64,
    values::ScalarValue,
)> {
    use crate::LogicalOperator::Join;
    let Join {
        kind: query::JoinKind::Left,
        left,
        right: last,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    let Join {
        kind: query::JoinKind::Left,
        left: a,
        right: b,
        conditions: first,
        on_probes: lower,
        lock: None,
        ..
    } = left.as_ref()
    else {
        return None;
    };
    if !on_probes.is_empty()
        || !lower.is_empty()
        || ![a, b, last].into_iter().all(|n| logical_scan(n).is_some())
    {
        return None;
    }
    let [join] = first.as_slice() else {
        return None;
    };
    let (outer, member) = access::join_equality(join, query::RelationIndex(1))?;
    if outer.relation.0 != 0 || !outer.column_type.sql_type.is_signed_integer() {
        return None;
    }
    let [
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        },
    ] = conditions.as_slice()
    else {
        return None;
    };
    let (col, key) = if matches!(left, Expr::Column(_)) {
        (left, right)
    } else {
        (right, left)
    };
    let Expr::Column(ColumnRef::Column(c)) = col else {
        return None;
    };
    let Expr::Coalesce { operands, .. } = key else {
        return None;
    };
    if c.relation.0 != 2
        || !col.sql_type()?.is_signed_integer()
        || col.sql_type()? != key.sql_type()?
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !operands
            .iter()
            .all(|e| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0<2))
    {
        return None;
    }
    let [x, y] = filters else { return None };
    let (driver, eq) = if crate::physical_planner::join::placement::prefix_filter(x, 1) {
        (x, y)
    } else {
        (y, x)
    };
    if !matches!(driver,Predicate::Compare{left:Expr::Column(ColumnRef::Column(v)),right:Expr::SignedInteger{..},..} if v.relation.0==0 && v.column_type.sql_type.is_signed_integer())
    {
        return None;
    }
    let Predicate::Compare {
        left: e,
        right: Expr::SignedInteger { .. },
        operator,
        ..
    } = eq
    else {
        return None;
    };
    if key != e || access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let mut restriction = eq.clone();
    if let Predicate::Compare { left, .. } = &mut restriction {
        *left = col.clone();
    }
    let target = c.catalog_id()?.0;
    let value = access::equality_key(&access::search_keys(&[restriction]), target)?;
    let LogicalOperator::Scan { table: middle, .. } = b.as_ref() else {
        return None;
    };
    let LogicalOperator::Scan {
        table: target_table,
        ..
    } = last.as_ref()
    else {
        return None;
    };
    Some((
        middle,
        target_table,
        outer.catalog_id()?.0,
        member,
        target,
        value,
    ))
}
