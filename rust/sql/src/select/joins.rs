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

//! Cost and reorder independent, filtered inputs only after authorization.
//! The regular optimizer still lowers the resulting tree. In particular,
//! a security barrier always keeps its own projection and filter scope.
use catalog::{Oid, Resolver};
use query::{
    ColumnRef, Expr, Function, Predicate, Query, RangeTableEntry as Entry, RelationIndex,
    RelationRef, Var,
};
use sql_types::postgres::{Comparison, routines::Volatility};

pub(crate) struct Input {
    pub relation: Oid,
    pub name: String,
    pub alias: String,
    pub view: Option<String>,
    pub key: Expr,
    pub filters: Vec<Predicate>,
    pub above: Vec<Predicate>,
    pub barrier: bool,
    rows: f64,
}

pub(crate) struct Join {
    pub outer: Input,
    pub inner: Input,
    pub swapped: bool,
}

fn simple(q: &Query<'_>) -> bool {
    !q.options.distinct
        && q.lock.is_none()
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.order.is_empty()
        && q.limit.is_none()
        && q.subqueries.is_empty()
        && q.common_tables.is_empty()
        && q.set.is_none()
        && q.projection
            .iter()
            .all(|t| matches!(t.expression, Expr::Column(ColumnRef::Column(_))))
}

fn base<'a, 's>(entry: &'a Entry<'s>) -> Option<(&'a RelationRef<'s>, Option<&'a Query<'s>>)> {
    let (table, scope) = match entry {
        Entry::Table(table) => (table, None),
        Entry::View { query, .. } if simple(query) => {
            let [Entry::Table(table)] = query.relations.as_slice() else {
                return None;
            };
            (table, Some(query.as_ref()))
        }
        _ => return None,
    };
    (table.sampling.is_none()
        && table.snapshot.is_none()
        && table.index_hints.is_none()
        && table.partitions.is_none()
        && !table.only)
        .then_some((table, scope))
}

fn column(mut var: Var, view: Option<&Query<'_>>, relation: usize) -> Option<Expr> {
    if let Some(view) = view {
        let slot = var.catalog_id()?.0.checked_sub(1)?;
        let Expr::Column(ColumnRef::Column(base)) = &view.projection.get(slot as usize)?.expression
        else {
            return None;
        };
        var = base.clone();
    }
    var.relation = RelationIndex(relation);
    Some(Expr::Column(ColumnRef::Column(var)))
}

fn restriction(p: &Predicate) -> Option<(Oid, &Expr, i64)> {
    let Predicate::Truth(Expr::Call {
        function: Function::Sql {
            operator: Some(op), ..
        },
        operands,
        ..
    }) = p
    else {
        return None;
    };
    let [expression, bound] = operands.as_ref() else {
        return None;
    };
    if let Predicate::Truth(test) = p {
        if test.exceeds_volatility(Volatility::Immutable)
            || test.references_outer()
            || test.uses_parameter()
        {
            return None;
        }
    }
    Some((
        *op,
        expression,
        super::constant_value(bound)?.as_i64().ok()??,
    ))
}

fn estimate(
    resolver: Resolver<'_, '_>,
    entry: &Entry<'_>,
    key: Var,
    filters: &[Predicate],
) -> error::Result<Option<Input>> {
    let Some((base, scope)) = base(entry) else {
        return Ok(None);
    };
    let via = match entry {
        Entry::View { table, .. } => Some(table.id),
        _ => None,
    };
    let barrier = via
        .map(|oid| resolver.security_barrier(oid))
        .transpose()?
        .unwrap_or(false);
    let name = String::from_utf8(base.name.clone())?;
    let alias = base
        .alias
        .as_ref()
        .map_or_else(|| name.clone(), |s| String::from_utf8_lossy(s).into_owned());
    let mut rows = resolver.analyzed_rows(base.id)?;
    if rows < 1.0 {
        return Ok(None);
    }
    let mut local = scope.map_or_else(Vec::new, |q| q.filter.clone());
    let mut above = Vec::new();
    for filter in filters {
        if matches!(filter, Predicate::Compare { .. }) {
            continue;
        }
        let mut term = filter.clone();
        let mut sides = [false; 2];
        let mut resolved = true;
        term.substitute_columns(&mut |var, _| {
            sides[var.relation.0] = true;
            let result = column(var, scope, 0);
            resolved &= result.is_some();
            result
        });
        if !sides[key.relation.0] {
            continue;
        }
        if !resolved || sides.iter().all(|side| *side) {
            return Ok(None);
        }
        if barrier {
            above.push(term);
        } else {
            local.push(term);
        }
    }
    for term in &local {
        let Some((op, expr, bound)) = restriction(term) else {
            return Ok(None);
        };
        rows *= resolver
            .scalar_selectivity(base, via, op, expr, bound)?
            .unwrap_or(1.0 / 3.0);
    }
    for _ in &above {
        rows *= 1.0 / 3.0;
    }
    let Some(key) = column(key, scope, 0) else {
        return Ok(None);
    };
    Ok(Some(Input {
        relation: base.id,
        name,
        alias,
        key,
        filters: local,
        above,
        barrier,
        view: via.map(|_| String::from_utf8_lossy(entry.visible_name()).into_owned()),
        rows: rows.max(1.0),
    }))
}

pub(super) fn reorder(
    resolver: Resolver<'_, '_>,
    q: &mut Query<'_>,
) -> error::Result<Option<Join>> {
    let [left, right] = q.relations.as_slice() else {
        return Ok(None);
    };
    if q.sources.roots.len() != 2 || !simple(q) {
        return Ok(None);
    }
    let mut equality = None;
    for term in &q.filter {
        match term {
            Predicate::Compare {
                operator,
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                ..
            } if operator.operation() == Some(Comparison::Eq)
                && a.relation != b.relation
                && a.column_type.sql_type.is_signed_integer()
                && equality.is_none() =>
            {
                equality = Some(if a.relation.0 == 0 { (a, b) } else { (b, a) });
            }
            _ if restriction(term).is_some() => {}
            _ => return Ok(None),
        }
    }
    let Some((a, b)) = equality else {
        return Ok(None);
    };
    if q.filter.len() == 1 && !matches!(left, Entry::View { .. }) {
        return Ok(None);
    }
    let Some(mut outer) = estimate(resolver, left, a.clone(), &q.filter)? else {
        return Ok(None);
    };
    let Some(mut inner) = estimate(resolver, right, b.clone(), &q.filter)? else {
        return Ok(None);
    };
    if outer.barrier != inner.barrier
        || outer.view.is_some() != inner.view.is_some()
        || outer.filters.is_empty() && inner.filters.is_empty()
    {
        return Ok(None);
    }
    let indexed = |input: &Input| -> error::Result<bool> {
        let Expr::Column(ColumnRef::Column(var)) = &input.key else {
            return Ok(false);
        };
        Ok(resolver.has_probe_index(
            input.relation,
            var.catalog_id().ok_or_else(sql_error::invalid_row)?.0,
        )?)
    };
    let swapped = if outer.barrier {
        inner.rows < outer.rows
    } else {
        inner.rows * 8.0 < inner.rows + resolver.analyzed_rows(outer.relation)? && indexed(&outer)?
    };
    if swapped {
        std::mem::swap(&mut outer, &mut inner);
        q.relations.swap(0, 1);
        let mut flip = |var: Var, _| {
            let slot = 1 - var.relation.0;
            column(var, None, slot)
        };
        for target in &mut q.projection {
            target.expression.substitute_columns(&mut flip);
        }
        for p in &mut q.filter {
            p.substitute_columns(&mut flip);
        }
    }
    if inner.view.is_some() && !inner.barrier {
        let Entry::View { query, .. } = &mut q.relations[0] else {
            unreachable!()
        };
        query.filter.clone_from(&outer.filters);
        let Entry::View { query, .. } = &mut q.relations[1] else {
            unreachable!()
        };
        let mut pull_up = |var: Var, _| {
            (var.relation.0 == 1)
                .then(|| column(var, Some(query), 1))
                .flatten()
        };
        for target in &mut q.projection {
            target.expression.substitute_columns(&mut pull_up);
        }
        q.filter.retain(|p| matches!(p, Predicate::Compare { .. }));
        for p in &mut q.filter {
            p.substitute_columns(&mut pull_up);
        }
        q.filter.extend(inner.filters.iter().cloned().map(|mut p| {
            p.substitute_columns(&mut |var, _| column(var, None, 1));
            p
        }));
        q.relations[1] = query.relations.remove(0);
    }
    Ok(Some(Join {
        outer,
        inner,
        swapped,
    }))
}
