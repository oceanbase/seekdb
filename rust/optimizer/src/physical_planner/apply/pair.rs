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

//! Correlate two product arms with a table of witness pairs.
use crate::{LogicalOperator, ScalarProbe, Statistics, access};
use query::{ColumnRef, Comparison, Expr, Predicate, Var};
use sql_types::ColumnDesc;

pub struct PairProbe {
    pub keys: Keys,
    pub left: sql_types::Oid,
    pub right: sql_types::Oid,
    pub witness: sql_types::Oid,
}
pub struct Keys {
    pub candidates: [u64; 2],
    pub witnesses: [u64; 2],
    pub layout: [ColumnDesc; 2],
    pub upper: i64,
    pub unique: bool,
}

pub fn equality(p: &Predicate) -> Option<(&Var, &Var)> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return None;
    };
    let (
        Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(a),
        },
        Expr::Column(ColumnRef::Column(b)),
    ) = (match (left, right) {
        (Expr::OuterColumn { .. }, _) => (left, right),
        _ => (right, left),
    })
    else {
        return None;
    };
    (access::key_comparison(*operator) == Some(Comparison::Eq)
        && b.relation.0 == 0
        && a.column_type.sql_type == b.column_type.sql_type
        && a.column_type.sql_type.is_signed_integer())
    .then_some((a, b))
}

fn inspect(
    predicates: &[Predicate],
    test: &Predicate,
    projection: &[query::TargetEntry<'_>],
) -> Option<Keys> {
    let [a, b] = predicates else { return None };
    let mut pairs = [equality(a)?, equality(b)?];
    pairs.sort_by_key(|(v, _)| v.relation.0);
    let [(x, u), (y, v)] = pairs;
    if x.relation.0 != 0 || y.relation.0 != 1 || u.identity == v.identity {
        return None;
    }
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(key)),
        operator,
        right: Expr::SignedInteger { value, .. },
        ..
    } = test
    else {
        return None;
    };
    if key.relation != x.relation
        || key.identity != x.identity
        || access::key_comparison(*operator) != Some(Comparison::Lt)
    {
        return None;
    }
    let candidates = [x.catalog_id()?.0, y.catalog_id()?.0];
    let witnesses = [u.catalog_id()?.0, v.catalog_id()?.0];
    if !projection.iter().all(|p| {
        matches!(&p.expression,Expr::Column(ColumnRef::Column(v))
        if v.catalog_id().is_some_and(|id|candidates.get(v.relation.0)==Some(&id.0)))
    }) {
        return None;
    }
    Some(Keys {
        candidates,
        witnesses,
        layout: [x.column_type.clone(), y.column_type.clone()],
        upper: *value,
        unique: false,
    })
}

pub(super) fn choose<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    filters: &[Predicate],
    probes: &[(usize, ScalarProbe<'_>)],
    projection: &[query::TargetEntry<'_>],
) -> Result<Option<PairProbe>, C::Error> {
    let LogicalOperator::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = outer
    else {
        return Ok(None);
    };
    let [(id, ScalarProbe::Rows(p))] = probes else {
        return Ok(None);
    };
    let (
        LogicalOperator::Scan {
            table: l,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: r,
            lock: None,
            ..
        },
        LogicalOperator::Scan {
            table: source,
            lock: None,
            ..
        },
    ) = (&**left, &**right, &p.input)
    else {
        return Ok(None);
    };
    if !conditions.is_empty()
        || !on_probes.is_empty()
        || [l, r, source]
            .iter()
            .any(|t| t.index_hints.is_some() || t.sampling.is_some())
        || !catalog.join_methods().nested_loop
        || !catalog.index_scans_enabled()
        || p.independent
        || p.kind != query::SubqueryKind::Set
        || !p.children.is_empty()
        || !p.order.is_empty()
        || p.limit.count.is_some()
        || p.limit.offset != 0
        || !p.target.expression.is_immutable()
    {
        return Ok(None);
    }
    let [a, b] = filters else { return Ok(None) };
    let exists = |e: &Predicate| matches!(e,Predicate::Exists{negated:false,query:Expr::Subquery{index,..}} if index==id);
    let test = if exists(a) {
        b
    } else if exists(b) {
        a
    } else {
        return Ok(None);
    };
    let Some(mut path) = inspect(&p.predicates, test, projection) else {
        return Ok(None);
    };
    path.unique = catalog.strict_join_columns(source, &path.witnesses)?;
    if !path.unique && !catalog.join_methods().merge {
        return Ok(None);
    }
    let [x, y] = path.candidates;
    catalog.prepare_access(l, &[])?;
    let Some(left) = catalog.strict_point_access(l, x)? else {
        return Ok(None);
    };
    catalog.prepare_access(r, &[])?;
    let Some(right) = catalog.strict_point_access(r, y)? else {
        return Ok(None);
    };
    catalog.prepare_access(source, &[])?;
    let Some(witness) = catalog
        .ordered_access(source, &path.witnesses, &path.witnesses, true)?
        .filter(|path| !path.fetch_heap && path.positions == [0, 1])
    else {
        return Ok(None);
    };
    Ok(Some(PairProbe {
        keys: path,
        left,
        right,
        witness: witness.index,
    }))
}
