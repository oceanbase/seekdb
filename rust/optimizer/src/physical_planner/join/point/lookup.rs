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

//! Explicit indexes for the two ends of a left-deep join. A proof
//! about the consumer is separate from the concrete index it permits.
use super::super::{nested::Candidate, placement::JoinPrefix, sequence::Sequence};
use super::Access;
use crate::{
    LogicalOperator, Statistics, access,
    physical_planner::scan::{IndexKey, choose::Demand},
};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::Oid;
use values::ScalarValue;

#[derive(Clone)]
pub struct Lookups {
    pub unique_driver: bool,
    pub driver: Option<Driver>,
    pub inner: Option<Inner>,
}

#[derive(Clone)]
pub enum Driver {
    Point(Oid, ScalarValue),
    Covered(Oid, ScalarValue),
    Range { index: Oid, lower: i64, upper: i64 },
}
#[derive(Clone)]
pub enum Inner {
    Cover(Oid),
    Tuples(Vec<Option<(Oid, Vec<u64>)>>),
    Any(Oid, Vec<u64>),
    Nested(Oid, i64),
}

fn lookup_key(filters: &[Predicate]) -> Option<u64> {
    let [
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            ..
        },
    ] = filters
    else {
        return None;
    };
    Some(v.catalog_id()?.0)
}

fn driver<C: Statistics>(
    catalog: &mut C,
    table: &crate::ScanBinding<'_>,
    filters: &[Predicate],
    covered: bool,
    range: bool,
) -> Result<Option<Driver>, C::Error> {
    let Some(column) = lookup_key(filters) else {
        return Ok(None);
    };
    let keys = access::search_keys(filters);
    let Some(key) = access::index_search_key(&keys, column, range) else {
        return Ok(None);
    };
    catalog.prepare_access(table, &[])?;
    Ok(match key {
        IndexKey::Point(value) if covered => catalog
            .strict_point_access(table, column)?
            .map(|index| Driver::Covered(index, value)),
        IndexKey::Point(value) => catalog
            .strict_lookup(table, column)?
            .map(|index| Driver::Point(index, value)),
        IndexKey::SignedRange { lower, upper } => catalog
            .ordered_access(table, &[column], &[column], true)?
            .filter(|index| index.positions == [0])
            .map(|p| Driver::Range {
                index: p.index,
                lower,
                upper,
            }),
        IndexKey::Tuple(_) => None,
    })
}

fn trailing<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    request: Option<&Access>,
    candidate: Candidate,
    filters: &[Predicate],
    independent: bool,
) -> Result<Option<Inner>, C::Error> {
    use LogicalOperator::{Join, Scan};
    let Join {
        right,
        conditions,
        on_probes,
        kind,
        ..
    } = node
    else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled() {
        return Ok(None);
    }
    if let Some(Access::NestedKey { column, value }) = request {
        let Join { left, .. } = right.as_ref() else {
            return Ok(None);
        };
        let Scan { table, .. } = left.as_ref() else {
            return Ok(None);
        };
        if !independent || candidate.split != 1 {
            return Ok(None);
        }
        catalog.prepare_access(table, &[])?;
        let keys = [*column];
        return Ok(catalog
            .ordered_access(table, &keys, &keys, true)?
            .filter(|p| !p.fetch_heap && p.positions == [0])
            .map(|p| Inner::Nested(p.index, *value)));
    }
    let Scan { table, .. } = right.as_ref() else {
        return Ok(None);
    };
    let relation = RelationIndex(candidate.split);
    let nested = catalog.join_methods().nested_loop;
    match request {
        Some(Access::Composite(_)) => {
            // Each optional table can declare a different key order or
            // lack a covering index. Retain the choice for every edge.
            let mut lookups = Vec::new();
            let mut current = node;
            while let Join {
                left,
                right,
                conditions,
                ..
            } = current
            {
                let Scan {
                    table, relation, ..
                } = right.as_ref()
                else {
                    return Err(crate::Unsupported.into());
                };
                let keys = conditions
                    .iter()
                    .map(|p| {
                        let (outer, id) = access::join_equality(p, *relation)?;
                        Some((id, outer.catalog_id()?.0))
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or(crate::Unsupported)?;
                let ids = keys.iter().map(|&(id, _)| id).collect::<Vec<_>>();
                catalog.prepare_access(table, &[])?;
                lookups.push(
                    catalog
                        .ordered_access(table, &ids, &ids, true)?
                        .filter(|p| !p.fetch_heap && p.positions.len() == ids.len())
                        .map(|p| (p.index, p.positions.iter().map(|&i| keys[i].1).collect())),
                );
                current = left;
            }
            lookups.reverse();
            Ok(Some(Inner::Tuples(lookups)))
        }
        Some(Access::KeyAlternatives)
            if candidate.split == 1
                && nested
                && independent
                && on_probes.is_empty()
                && !candidate.probe.small =>
        {
            let predicate = match (kind, conditions.as_slice(), filters) {
                (JoinKind::Inner, [], [p]) | (JoinKind::Inner | JoinKind::Left, [p], []) => p,
                _ => return Ok(None),
            };
            let Some((vars, key)) = access::join_keys(predicate, relation) else {
                return Ok(None);
            };
            let Some(columns) = vars
                .iter()
                .map(|v| {
                    if v.relation.0 != 0 || !v.column_type.sql_type.is_signed_integer() {
                        return None;
                    }
                    Some(v.catalog_id()?.0)
                })
                .collect::<Option<Vec<_>>>()
                .filter(|v| v.len() > 1)
            else {
                return Ok(None);
            };
            catalog.prepare_access(table, &[])?;
            Ok(catalog
                .strict_point_access(table, key)?
                .map(|index| Inner::Any(index, columns)))
        }
        Some(Access::ProjectedKey | Access::Lookup | Access::KeyProduct)
            if nested || matches!(request, Some(Access::ProjectedKey)) =>
        {
            let Some((_, column)) = conditions
                .first()
                .and_then(|p| access::join_equality(p, relation))
            else {
                return Ok(None);
            };
            catalog.prepare_access(table, &[])?;
            Ok(catalog
                .strict_point_access(table, column)?
                .map(Inner::Cover))
        }
        _ => Ok(None),
    }
}

pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    candidate: Candidate,
    request: Option<&Access>,
    sequence: Option<&Sequence>,
) -> Result<Option<Box<Lookups>>, C::Error> {
    use LogicalOperator::{Filter, Join, Scan};
    if demand.prefix {
        return Ok(None);
    }
    let mut first = node;
    let mut kind = JoinKind::Inner;
    let mut nullable = false;
    while let Join {
        left, kind: edge, ..
    } = first
    {
        kind = *edge;
        nullable |= matches!(edge, JoinKind::Right | JoinKind::Full);
        first = left;
    }
    let mut filters = demand.filters.to_vec();
    let mut pushed_point = false;
    if let Filter { input, predicates } = first {
        if let (
            Scan {
                table, lock: None, ..
            },
            [predicate],
        ) = (input.as_ref(), predicates.as_slice())
        {
            if candidate.base == 0 && !demand.correlated && catalog.index_scans_enabled() {
                if let Some(column) = crate::logical_optimizer::fixed_column(predicate) {
                    pushed_point = catalog.strict_join_key(table, column)?;
                }
            }
        }
        filters.extend_from_slice(predicates);
        first = input;
    }
    if request.is_none() && sequence.is_none() && !pushed_point {
        return Ok(None);
    }
    let mut unique_driver = false;
    let mut restriction = None;
    let product = matches!(request, Some(Access::KeyProduct));
    let indexed = catalog.index_scans_enabled();
    let lookup = matches!(request, Some(Access::Lookup | Access::KeyProduct))
        && indexed
        && catalog.join_methods().nested_loop;
    let range = matches!(sequence, Some(Sequence::Inherited(_) | Sequence::Probe(_)));
    let early = JoinPrefix {
        width: candidate.base + 1,
        kind,
        nullable,
    }
    .take_filters(&mut filters, false, candidate.probe.restricted_driver);
    if let Scan { table, .. } = first {
        if product {
            if let Some(column) = lookup_key(&early) {
                unique_driver = catalog.strict_join_key(table, column)?;
            }
        }
        if candidate.base == 0
            && (pushed_point
                || lookup
                || range
                || matches!(sequence, Some(Sequence::Movable(_)))
                || matches!(request, Some(Access::Derived(_) | Access::Composite(_)))
                || indexed && matches!(request, Some(Access::FixedGroup)))
        {
            restriction = driver(catalog, table, &early, product && lookup, range)?;
        }
    }
    let inner = trailing(
        catalog,
        node,
        request,
        candidate,
        &filters,
        candidate.base == 0 && !demand.correlated,
    )?;
    Ok(
        (unique_driver || restriction.is_some() || inner.is_some()).then(|| {
            Box::new(Lookups {
                unique_driver,
                driver: restriction,
                inner,
            })
        }),
    )
}
