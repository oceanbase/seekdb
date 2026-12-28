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

//! Compare the total work and startup costs of aligned partition joins.
//! Leaf positions refer to both parents, without allocating execution handles.
use crate::physical_planner::scan::choose::Demand;
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnRef, Expr, JoinKind, Predicate, Var};
use sql_types::Oid;

pub struct Leaf {
    pub position: usize,
    pub rows: [f32; 2],
    pub distinct: Option<f32>,
    pub indexes: Option<(Option<Oid>, Oid)>,
}

pub struct PartitionJoin {
    pub choice: Choice,
    pub kind: JoinKind,
    pub keys: [u64; 2],
    pub predicate: Predicate,
    pub order: Option<query::SortKey>,
    pub leaves: Vec<Partition>,
}

pub struct Partition {
    pub position: usize,
    pub indexes: Option<(Option<Oid>, Oid)>,
    pub reuse: bool,
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
) -> Result<Option<PartitionJoin>, C::Error> {
    use LogicalOperator::*;
    let Project { input, columns, .. } = node else {
        return Ok(None);
    };
    if demand.limit.count.is_none()
        || demand.distinct.is_some()
        || !catalog.join_methods().partitionwise
        || !catalog.join_methods().nested_loop
    {
        return Ok(None);
    }
    let (join, filters) = match input.as_ref() {
        Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        other => (other, &[][..]),
    };
    let Some(request) = Request::choose(join, columns, filters, demand.order, demand.limit) else {
        return Ok(None);
    };
    let Join { left, right, .. } = join else {
        return Ok(None);
    };
    let (Scan { table: left, .. }, Scan { table: right, .. }) = (left.as_ref(), right.as_ref())
    else {
        return Ok(None);
    };
    catalog.prepare_access(left, &[])?;
    catalog.prepare_access(right, &[])?;
    let ordered = request.order.is_some();
    let pairs = catalog.join_leaves([left, right], request.keys, &request.inner_key, ordered)?;
    if pairs.is_empty() {
        return Ok(None);
    }
    let mut costs = Costs::default();
    let mut indexed = catalog.index_scans_enabled();
    let mut leaves = Vec::with_capacity(pairs.len());
    for Leaf {
        position,
        rows: [n, m],
        distinct,
        indexes,
    } in pairs
    {
        let distinct = distinct.unwrap_or(m.min(200.)).max(1.);
        let reuse = catalog.memoize_enabled() && distinct < n;
        costs.add(n.max(1.), m.max(1.), distinct, reuse);
        indexed &= indexes.is_some();
        leaves.push(Partition {
            position,
            indexes,
            reuse,
        });
    }
    let choice = costs.choose(
        request.demand,
        indexed,
        catalog.join_methods().hash,
        ordered,
    );
    if ordered && choice != Choice::Lookup {
        return Ok(None);
    }
    if choice != Choice::Lookup {
        for leaf in &mut leaves {
            leaf.indexes = None;
            leaf.reuse = false;
        }
    }
    Ok(Some(PartitionJoin {
        choice,
        kind: request.kind,
        keys: request.keys,
        predicate: request.predicate,
        order: request.order,
        leaves,
    }))
}
pub fn plain_scan(scan: &LogicalOperator<'_>) -> Option<usize> {
    let LogicalOperator::Scan {
        table,
        relation,
        lock: None,
        ..
    } = scan
    else {
        return None;
    };
    (table.index_hints.is_none()
        && table.sampling.is_none()
        && table.snapshot.is_none()
        && table.partitions.is_none())
    .then_some(relation.0)
}

pub fn field(expr: &Expr) -> Option<&Var> {
    let e = match expr {
        Expr::Call {
            function: query::Function::Cast,
            operands,
            ..
        } if expr.sql_type()?.oid() == Oid::TEXT => {
            let [arg] = operands.as_ref() else {
                return None;
            };
            if !matches!(arg.sql_type()?.oid(), Oid::VARCHAR | Oid::TEXT) {
                return None;
            }
            arg
        }
        _ => expr,
    };
    let Expr::Column(ColumnRef::Column(v)) = e else {
        return None;
    };
    Some(v)
}

pub fn equality(p: &Predicate) -> Option<[&Var; 2]> {
    let [a, b] = variables(p)?;
    match (a.relation.0, b.relation.0) {
        (0, 1) => Some([a, b]),
        (1, 0) => Some([b, a]),
        _ => None,
    }
}

pub fn variables(p: &Predicate) -> Option<[&Var; 2]> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (a, b) = (left.sql_type()?, right.sql_type()?);
    if !((a.is_signed_integer() || matches!(a.oid(), Oid::FLOAT4 | Oid::FLOAT8)) && a == b)
        && ![a, b].iter().all(|t| {
            matches!(t.oid(), Oid::VARCHAR | Oid::TEXT)
                && t.text_collation() == Some(charset::TextCollation::C)
        })
    {
        return None;
    }
    Some([field(left)?, field(right)?])
}

struct Request {
    keys: [u64; 2],
    predicate: Predicate,
    inner_key: Expr,
    order: Option<query::SortKey>,
    demand: f32,
    kind: JoinKind,
}

impl Request {
    fn choose(
        node: &LogicalOperator<'_>,
        projection: &[query::TargetEntry<'_>],
        filters: &[Predicate],
        order: &[query::SortKey],
        limit: crate::RowLimit,
    ) -> Option<Self> {
        let count = limit.count?;
        let LogicalOperator::Join {
            left,
            right,
            kind,
            conditions,
            on_probes,
            lock: None,
            ..
        } = node
        else {
            return None;
        };
        if count == 0
            || !matches!(kind, JoinKind::Inner | JoinKind::Left)
            || !on_probes.is_empty()
            || plain_scan(left)? != 0
            || plain_scan(right)? != 1
        {
            return None;
        }
        let pred = match (conditions.as_slice(), filters) {
            ([p], []) => p,
            ([], [p]) if *kind == JoinKind::Inner => p,
            _ => return None,
        };
        let [a, b] = equality(pred)?;
        let ty = &a.column_type.sql_type;
        if ty != &b.column_type.sql_type
            || !(ty.is_signed_integer()
                || matches!(ty.oid(), sql_types::Oid::VARCHAR | sql_types::Oid::TEXT))
        {
            return None;
        }
        let keys = [a.catalog_id()?.0, b.catalog_id()?.0];
        let ordered = !order.is_empty();
        for entry in projection {
            let Expr::Column(ColumnRef::Column(var)) = &entry.expression else {
                return None;
            };
            if ordered && *keys.get(var.relation.0)? != var.catalog_id()?.0 {
                return None;
            }
        }
        let order = match order {
            [] => None,
            [sort]
                if a.column_type.sql_type.is_signed_integer()
                    && sort.nulls_first == sort.descending
                    && matches!(sort.comparison, sql_types::query::SortComparison::Default) =>
            {
                let Expr::Column(ColumnRef::Column(var)) = (match &sort.expression {
                    Expr::OutputRef { index, .. } => &projection.get(index.0)?.expression,
                    e => e,
                }) else {
                    return None;
                };
                if var.relation.0 != 0 || var.catalog_id()?.0 != keys[0] {
                    return None;
                }
                Some(sort.clone())
            }
            _ => return None,
        };
        Some(Self {
            keys,
            predicate: pred.clone(),
            inner_key: Expr::Column(ColumnRef::Column(b.clone())),
            order,
            demand: count.saturating_add(limit.offset) as f32,
            kind: *kind,
        })
    }
}

#[derive(Default)]
struct Costs {
    rows: f32,
    material: f32,
    lookup: f32,
    hash: f32,
    startup: f32,
}
#[derive(PartialEq)]
pub enum Choice {
    Materialize,
    Lookup,
    Hash,
}
impl Costs {
    // A materialized inner path pays the comparison cost on every
    // candidate pair. A cached point path pays for distinct probes and
    // then copies hits. The first hash table is built before any output.
    fn add(&mut self, n: f32, m: f32, distinct: f32, reuse: bool) {
        let rows = n * m / distinct;
        if self.rows == 0. {
            self.startup = 1. + 0.0225 * m;
        }
        self.rows += rows;
        self.material += 2. + 0.01 * (n + m) + 0.015 * n * m;
        let probes = if reuse { distinct } else { n };
        self.lookup += 1. + 0.01 * n + 0.28 * probes + 0.02 * rows;
        self.hash += 2. + 0.0225 * m + 0.0125 * n + 0.01125 * rows;
    }
    fn choose(&self, demand: f32, indexed: bool, hash: bool, ordered: bool) -> Choice {
        let fraction = (demand / self.rows).min(1.);
        let sort = if ordered {
            self.rows * 0.005 * demand.max(2.).log2()
        } else {
            0.
        };
        // Sorting consumes the full input even for a bounded result.
        let share = if ordered { 1. } else { fraction };
        let material = self.material * share + sort;
        let build = if hash {
            self.startup + (self.hash - self.startup) * share + sort
        } else {
            f32::INFINITY
        };
        let lookup = 0.15 + self.lookup * fraction;
        if indexed && lookup < build.min(material) {
            Choice::Lookup
        } else if build < material {
            Choice::Hash
        } else {
            Choice::Materialize
        }
    }
}
