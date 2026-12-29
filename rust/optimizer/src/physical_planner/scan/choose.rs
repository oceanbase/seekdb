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

//! Decide keyed lookups and ordered index access while the query still
//! consists of logical columns. All competing paths use one prepared source.

use super::{AccessMethod, IndexKey, ScanMetadata, ScanStrategy, access, fulltext};
use crate::physical_planner::{aggregate::AggregateStrategy, cost as scan_cost};
use crate::{LogicalOperator, RowLimit, ScanBinding, Statistics, Unsupported};
use access::IndexPolicy;
use catalog_types::name_matches;
use query::{FulltextMatch, Predicate, RelationIndex, SortKey, TargetEntry};
use values::{HeapFetch, PrimaryKeySelection, ScalarValue, TupleSearch};
pub mod covering;
pub(crate) mod extrema;
mod grouping;
pub mod parallel;

/// The projection, order and filtering belong to one scope. A nested
/// projection, join or set operand starts a new access request.
#[derive(Clone, Copy, Default)]
pub(crate) struct Demand<'a> {
    pub limit: RowLimit,
    pub order: &'a [SortKey],
    pub order_id: Option<crate::path::OrderId>,
    pub distinct: Option<usize>,
    pub hash_distinct: bool,
    pub requested_order: usize,
    pub set_member: bool,
    /// The enclosing ordered UNION ALL owns the leaf access methods.
    pub merge_union: bool,
    pub startup: bool,
    pub grouped: bool,
    pub prefix: bool,
    /// A surrounding operator must bind a filter on the first table.
    pub fixed_driver: bool,
    /// Reuse the independent inner scan of a derived Cartesian product.
    pub buffer_product: bool,
    pub chain: &'a [crate::physical_planner::join::nested::Candidate],
    pub nullable: bool,
    pub correlated: bool,
    pub ranges: &'a [query::RelationIndex],
    pub filters: &'a [Predicate],
    pub window_filters: &'a [Predicate],
    pub projected:Option<&'a super::super::join::projection::Projected>,
    pub fixed_distinct:bool,
    pub parallel: bool,
    pub root_projection:bool,
}

struct Requirements<'a, 'sql> {
    projection: &'a [TargetEntry<'sql>],
    final_outputs: &'a [usize],
    group_keys: &'a [SortKey],
    group_sets: &'a [Vec<usize>],
    having: &'a [Predicate],
    filter: &'a [Predicate],
    order: &'a [SortKey],
    dependent_keys: &'a [usize],
    distinct: bool,
    distinct_on: usize,
    lock: bool,
    set_member: bool,
    selected: ScanStrategy,
}

fn direct<'a, 'sql>(
    node: &'a LogicalOperator<'sql>,
) -> Option<(&'a LogicalOperator<'sql>, &'a [Predicate])> {
    use LogicalOperator::*;
    let input = match node {
        Project { input, .. } | Window { input, .. } | Aggregate { input, .. } => input.as_ref(),
        _ => return None,
    };
    let (input, predicates) = match input {
        Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        input => (input, &[][..]),
    };
    matches!(input, Scan { .. }).then_some((input, predicates))
}

pub(crate) fn prepare<C: Statistics>(
    catalog: &mut C,
    root: &mut LogicalOperator<'_>,
) -> Result<(), C::Error> {
    root.walk(crate::logical_optimizer::Traversal::TopDown, &mut |node| {
        crate::physical_planner::probe::select(catalog, node)?;
        if let Some((LogicalOperator::Scan { table, .. }, predicates)) = direct(node) {
            catalog.prepare_access(table, predicates)?;
        }
        Ok(())
    })
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
    group: Option<&AggregateStrategy>,
) -> Result<Option<ScanStrategy>, C::Error> {
    use LogicalOperator::*;
    let Some((
        Scan {
            relation,
            table,
            lock,
            ..
        },
        predicates,
    )) = direct(node)
    else {
        return Ok(None);
    };
    let mut spec = Requirements {
        projection: &[],
        final_outputs: &[],
        group_keys: &[],
        group_sets: &[],
        having: &[],
        filter: predicates,
        order: demand.order,
        distinct: demand.distinct.is_some(),
        distinct_on: demand.distinct.unwrap_or_default(),
        lock: lock.is_some(),
        set_member: demand.set_member,
        dependent_keys: &[],
        selected: ScanStrategy::primary(PrimaryKeySelection::Full),
    };
    let mut filtered;
    match node {
        Project {
            columns,
            final_outputs,
            ..
        }
        | Window {
            columns,
            final_outputs,
            ..
        } => {
            spec.projection = columns;
            spec.final_outputs = final_outputs;
        }
        Aggregate {
            columns,
            keys,
            sets,
            having,
            ..
        } => {
            let group = group.ok_or(Unsupported)?;
            spec.projection = columns;
            spec.group_keys = keys;
            spec.group_sets = sets;
            spec.dependent_keys = &group.dependent_keys;
            if group.fixed_group {
                filtered = predicates.to_vec();
                filtered.extend_from_slice(having);
                spec.filter = &filtered;
            } else {
                spec.having = having;
            }
        }
        _ => return Err(Unsupported.into()),
    }
    if demand.correlated && lock.is_none() && catalog.index_scans_enabled() && table.sampling.is_none() && table.index_hints.is_none() {
        let Some((input,_))=direct(node) else{return Err(Unsupported.into())};
        if let Some(index)=super::lateral::lateral_key(catalog,input,spec.filter)?{
            spec.selected.access=AccessMethod::Outer(index);
        }else if spec.order.is_empty() && spec.filter.is_empty() && spec.group_keys.is_empty()
            && spec.group_sets.is_empty() && spec.having.is_empty()
            && spec.projection.iter().all(|t|matches!(t.expression,query::Expr::OuterColumn{..})){
            if let Some(index)=catalog.ordered_access(table,&[],&[],true)?{
                spec.selected.access=AccessMethod::Multiplicity(index.index);
            }
        }
        return Ok(Some(spec.selected));
    }
    let input = catalog.scan_metadata(table)?;
    if input.ordinary && matches!(node, Aggregate { .. }) {
        if let Some(strategy) = extrema::select(catalog, table, &spec, demand)? {
            spec.selected.access = AccessMethod::Extremum(Box::new(strategy));
            return Ok(Some(spec.selected));
        }
    }
    spec.selected.access = choose(
        &mut spec,
        *relation,
        table,
        &input,
        catalog,
        demand.parallel,
        demand.limit,
    )?;
    if !demand.parallel && table.index_hints.is_none() && input.ordinary {
        spec.selected.gather = parallel::choose(catalog, table, &mut spec, demand)?;
    }
    Ok(Some(spec.selected))
}

fn choose<C: Statistics>(
    spec: &mut Requirements<'_, '_>,
    relation: RelationIndex,
    source: &ScanBinding<'_>,
    input: &ScanMetadata<'_>,
    catalog: &C,
    parallel: bool,
    limit: RowLimit,
) -> Result<AccessMethod, C::Error> {
    let hint = source.index_hints.as_ref();
    if hint.is_some_and(|h| h.multiple) {
        return Err(Unsupported.into());
    }
    let matched = fulltext::match_predicate(spec.filter);
    if matched.is_some() && (hint.is_some() || parallel || spec.distinct) {
        return Err(Unsupported.into());
    }
    if let Some((column, search)) = matched {
        if !input.fulltext {
            return Err(Unsupported.into());
        }
        let matched = FulltextMatch {
            column,
            search: search.into(),
        };
        let access = fulltext::fulltext_search(
            matched,
            spec.projection,
            relation,
            catalog.fulltext_access(source)?,
        )?;
        spec.selected.consume_filter = true;
        return Ok(access);
    }
    if !input.ordinary {
        return Err(Unsupported.into());
    }
    if hint.is_none() && !parallel && !spec.lock && catalog.index_scans_enabled() {
        if let Some(path) = covered_lookup(catalog, source, input, spec)? {
            return Ok(path);
        }
    }
    if spec.set_member && hint.is_none() && !parallel && !spec.lock && catalog.index_scans_enabled()
    {
        if let Some(path) = covering::set_input(spec, source, input, catalog)? {
            return Ok(path);
        }
    }
    if hint.is_none()
        && !parallel
        && !catalog.hash_aggregation_enabled()
        && catalog.index_scans_enabled()
    {
        if let Some(path) = grouping::indexed_path(source, catalog, spec)? {
            return Ok(path);
        }
    }
    // A covering index ordered by the entire group key can feed the
    // streaming aggregate and also satisfy the final ordering.
    if hint.is_none()
        && !parallel
        && spec.filter.is_empty()
        && !spec.lock
        && !spec.distinct
        && !spec.order.is_empty()
        && spec.group_keys.len() == spec.order.len()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && catalog.index_scans_enabled()
    {
        use query::{ColumnRef, Expr};
        let column = |expr: &Expr| {
            let value = match expr {
                Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                value => value,
            };
            let Expr::Column(ColumnRef::Column(var)) = value else {
                return None;
            };
            Some(var.catalog_id()?.0)
        };
        let keys = spec
            .group_keys
            .iter()
            .zip(spec.order)
            .map(|(group, order)| {
                let id = column(&group.expression)?;
                (order.comparison == sql_types::query::SortComparison::Default
                    && !order.descending
                    && !order.nulls_first
                    && column(&order.expression) == Some(id))
                .then_some(id)
            })
            .collect::<Option<Vec<_>>>();
        if let Some(keys) = keys {
            let mut required = keys
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>();
            let mut simple = true;
            for target in spec.projection {
                simple &= covering::supported(&target.expression);
                target.expression.read_columns(&mut required);
                target.expression.visit_group_inputs(&[], &mut |expr| {
                    if let Expr::Aggregate(agg) = expr {
                        simple &= !agg.distinct && agg.order.is_empty();
                    }
                });
            }
            let required = required.into_iter().collect::<Vec<_>>();
            if let Some(path) = catalog
                .ordered_access(source, &keys, &required, false)?
                .filter(|path| {
                    simple && !path.fetch_heap && path.positions.iter().copied().eq(0..keys.len())
                })
            {
                spec.selected.input_order = path.positions;
                let key = values::TupleSearch {
                    heap: None,
                    bound: Vec::new(),
                    comparison: query::Comparison::Eq,
                    bitmap: false,
                };
                return Ok(AccessMethod::Index {
                    storage: path.index,
                    value: IndexKey::Tuple(key),
                });
            }
        }
    }
    // Row-independent expressions still have to be evaluated once per row.
    // A complete secondary index can supply the row stream without the heap.
    if hint.is_none()
        && !parallel
        && spec.distinct
        && spec.order.is_empty()
        && !spec.lock
        && spec.filter.is_empty()
        && spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && catalog.index_scans_enabled()
        && spec.projection.iter().all(|item| {
            matches!(&item.expression,
            query::Expr::Call { sql: Some(_), .. } if !item.expression.references_input())
        })
    {
        if let Some(path) = catalog.ordered_access(source, &[], &[], false)? {
            let key = values::TupleSearch {
                heap: None,
                bound: Vec::new(),
                comparison: query::Comparison::Eq,
                bitmap: false,
            };
            return Ok(AccessMethod::Index {
                storage: path.index,
                value: IndexKey::Tuple(key),
            });
        }
    }
    if hint.is_none()
        && !parallel
        && spec.filter.is_empty()
        && !spec.lock
        && !spec.order.is_empty()
        && (!spec.distinct || spec.distinct_on == spec.order.len())
        && spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && catalog.index_scans_enabled()
    {
        use query::{ColumnRef, Expr};
        let column = |expr: &Expr| {
            let Expr::Column(ColumnRef::Column(var)) = expr else {
                return None;
            };
            Some(var.catalog_id()?.0)
        };
        let window = spec
            .projection
            .iter()
            .any(|item| matches!(item.expression, Expr::Window(_)))
            && spec
                .projection
                .iter()
                .all(|item| matches!(item.expression, Expr::Window(_) | Expr::Column(_)));
        let deferred_set = spec.distinct_on > 0
            && spec
                .final_outputs
                .iter()
                .any(|&i| spec.projection[i].expression.contains_set_returning_call());
        let projected = if window || deferred_set {
            // A window or deferred set needs its argument columns even
            // when they do not appear as ordinary output columns.
            let mut required = std::collections::BTreeSet::new();
            for item in spec.projection {
                item.expression.read_columns(&mut required);
            }
            spec.projection
                .iter()
                .all(|item| covering::supported(&item.expression))
                .then(|| required.into_iter().collect())
        } else {
            spec.projection
                .iter()
                .map(|item| column(&item.expression))
                .collect::<Option<Vec<_>>>()
        };
        let keys = spec
            .order
            .iter()
            .map(|key| {
                if key.comparison != sql_types::query::SortComparison::Default
                    || key.descending
                    || key.nulls_first
                {
                    return None;
                }
                match &key.expression {
                    Expr::OutputRef { index, .. } => {
                        column(&spec.projection.get(index.0)?.expression)
                    }
                    expr => column(expr),
                }
            })
            .collect::<Option<Vec<_>>>();
        if let (Some(keys), Some(mut required)) = (keys, projected) {
            // An index may supply only a prefix. The remaining keys still
            // have to be read for the incremental sort, even if hidden.
            for &key in &keys {
                if !required.contains(&key) {
                    required.push(key);
                }
            }
            if let Some(path) = catalog
                .ordered_access(source, &keys, &required, false)?
                .filter(|path| {
                    spec.distinct || path.positions.iter().copied().eq(0..path.positions.len())
                })
            {
                let storage = path.index;
                spec.selected.input_order = path.positions;
                let key = values::TupleSearch {
                    heap: path.fetch_heap.then_some(values::HeapFetch::Ordered),
                    bound: Vec::new(),
                    comparison: query::Comparison::Eq,
                    bitmap: false,
                };
                return Ok(AccessMethod::Index {
                    storage,
                    value: IndexKey::Tuple(key),
                });
            }
        }
    }
    if hint.is_none()
        && !parallel
        && (spec.filter.is_empty() || limit.count == Some(1))
        && !spec.lock
        && !spec.distinct
        && spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && !spec.order.is_empty()
        && catalog.index_scans_enabled()
        && spec.projection.iter().enumerate().all(|(i, item)| {
            matches!(&item.expression, query::Expr::Column(query::ColumnRef::Column(var))
                if var.column_type.sql_type.oid() != sql_types::Oid::XID)
                || (limit.count.is_some() && spec.final_outputs.contains(&i))
        })
    {
        use query::{ColumnRef, Expr};
        let order = spec
            .order
            .iter()
            .map(|key| {
                if key.descending || key.nulls_first {
                    return None;
                }
                let expression = match &key.expression {
                    Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                    expr => expr,
                };
                let Expr::Column(ColumnRef::Column(var)) = expression else {
                    return None;
                };
                Some(var.catalog_id()?.0)
            })
            .collect::<Option<Vec<_>>>();
        if let Some(order) = order {
            // A short prefix can justify ordered heap fetches even when
            // the index does not cover all projected columns.
            let bounded = if let Some(count) = limit.count {
                let rows = catalog.estimated_rows(source)?.unwrap_or(1000.);
                (limit.offset.saturating_add(count) as f32) < rows / 10.
            } else {
                false
            };
            if let Some((storage, key)) =
                catalog.tuple_access(source, spec.filter, &order, bounded)?
            {
                spec.selected.input_order = (0..order.len()).collect();
                return Ok(AccessMethod::Index {
                    storage,
                    value: IndexKey::Tuple(key),
                });
            }
        }
    }
    if hint.is_none() && !spec.filter.is_empty() {
        if !spec.lock && !parallel && limit.count.is_none() && limit.offset == 0 {
            if let Some(keys) = crate::physical_planner::join::projection::bitmap_scan(catalog, source, spec.filter)? {
                return Ok(AccessMethod::BitmapOr(keys));
            }
        }
        if input.primary.is_none()
            && !input.row_key.is_empty()
            && !spec.lock
            && spec.filter.iter().any(|p| p.uses_parameter())
            && catalog.index_scans_enabled()
        {
            let columns = input.row_key.iter().filter_map(|id| {
                Some((
                    *id,
                    &input
                        .columns
                        .iter()
                        .find(|c| c.id == *id)?
                        .column_type
                        .sql_type,
                ))
            });
            if let Some(args) = access::point_arguments(spec.filter, columns, catalog.evaluator()) {
                if args
                    .iter()
                    .any(|arg| matches!(arg, values::KeyArgument::Parameter(_)))
                {
                    return Ok(AccessMethod::Point(args));
                }
            }
        }
        if let Some((storage, key)) = catalog.tuple_access(source, spec.filter, &[], false)? {
            return Ok(AccessMethod::Index {
                storage,
                value: IndexKey::Tuple(key),
            });
        }
    }
    let allowed = |name: &[u8]| {
        hint.is_none_or(|h| {
            h.names
                .iter()
                .any(|candidate| name_matches(false, candidate, name))
                != h.exclude
        })
    };
    let keys = access::search_keys(spec.filter);
    // A narrow, analyzed scan that fits on one page can test its
    // residuals without a second index-to-heap lookup.
    if hint.is_none()
        && catalog.seqscan_enabled()
        && !parallel
        && spec.order.is_empty()
        && spec.filter.len() > 1
        && keys.len() < spec.filter.len()
        && match catalog.analyzed_rows(source)? {
            Some(rows) => {
                scan_cost::heap_pages(f64::from(rows), catalog.estimated_payload(source)?) <= 1.0
            }
            None => false,
        }
    {
        return Ok(AccessMethod::Base(PrimaryKeySelection::Full));
    }
    if hint.is_none() && !catalog.index_scans_enabled() {
        return Ok(if parallel {
            AccessMethod::ParallelScan
        } else {
            AccessMethod::Base(PrimaryKeySelection::Full)
        });
    }
    let policy = match hint {
        None => IndexPolicy::Automatic,
        Some(h) if h.force => IndexPolicy::ForceIndex,
        _ if allowed(b"PRIMARY") => IndexPolicy::AllowPrimary,
        _ => IndexPolicy::ExcludePrimary,
    };
    use access::ScanPath;
    let path = access::read_access(&keys, input.primary, policy, || {
        catalog.index_access(source, allowed, |id, use_range| {
            access::index_search_key(&keys, id, use_range)
        })
    })?
    .ok_or(Unsupported)?;
    Ok(match path {
        ScanPath::Base(access::PrimaryKeySelection::Full) if parallel => AccessMethod::ParallelScan,
        ScanPath::Base(selection) => AccessMethod::Base(selection),
        ScanPath::Index((storage, value)) => AccessMethod::Index { storage, value },
    })
}

/// A single integer equality can read the bound prefix directly from
/// the index if the consumer needs only that key and literal outputs.
fn covered_lookup<C: Statistics>(
    catalog: &C,
    source: &ScanBinding<'_>,
    table: &ScanMetadata<'_>,
    spec: &Requirements<'_, '_>,
) -> Result<Option<AccessMethod>, C::Error> {
    if spec.distinct
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
    {
        return Ok(None);
    }
    let Some(point) = super::covering_point(spec.filter, spec.projection, table.primary) else {
        return Ok(None);
    };
    // A compact primary point already returns the projected key without
    // opening an index cursor. Keep it eligible for cached point reads.
    if table.primary == Some(point.column) && !spec.set_member {
        return Ok(None);
    }
    let Some(path) = catalog
        .ordered_access(source, &[point.column], &point.required, true)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(None);
    };
    let key = TupleSearch {
        heap: Some(HeapFetch::Member {
            position: 0,
            covered: true,
        }),
        bound: vec![ScalarValue::bigint(point.value)],
        comparison: query::Comparison::Eq,
        bitmap: false,
    };
    Ok(Some(AccessMethod::Index {
        storage: path.index,
        value: IndexKey::Tuple(key),
    }))
}
