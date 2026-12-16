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

//! Lower a logical query block against the statement's authorized storage handles.

use query::{RelationRef, FulltextMatch, RelationIndex};
use catalog_types::{FulltextIndex, name_matches};
use optimizer::{LogicalPlan, Unsupported};
use executor::plan::{
    IndexNestedLoopJoin, IndexProbe, PhysicalNode, PrimaryKeySelection, PrimaryScan, ScanAccess,
};
use scalar::InputSlot;

use super::access::{self, AccessStrategy, IndexPolicy};
use super::lower::{self, LoweredQuery, Lowering, LoweringError, ProjectionSpec};

#[derive(Clone, Default)]
pub struct ColumnOrigin {
    pub schema: Vec<u8>,
    pub alias: Vec<u8>,
    pub table: Vec<u8>,
    pub primary_key: Option<u64>,
}

pub enum ColumnOrigins {
    SingleTable(ColumnOrigin),
    Relations(Vec<ColumnOrigin>),
}

impl ColumnOrigins {
    pub fn get(&self, relation: Option<RelationIndex>) -> Option<&ColumnOrigin> {
        match self {
            Self::SingleTable(origin) => Some(origin),
            Self::Relations(origins) => relation.and_then(|RelationIndex(id)| origins.get(id)),
        }
    }
}

pub struct ScanTable<T> {
    pub handle: T,
    pub slots: Vec<u64>,
    pub origin: ColumnOrigin,
    pub ordinary: bool,
    pub fulltext: bool,
}

pub trait PlanCatalog {
    type Table;
    type Index;
    type Error: From<Unsupported> + From<LoweringError>;

    fn aggregate(
        &self,
        call: &query::Aggregate,
    ) -> Result<sql_types::postgres::routines::AggregateDefinition, Self::Error>;
    fn btree_strategy(
        &self, operator: query::ComparisonOperator,
    ) -> Result<Option<query::Comparison>, Self::Error>;
    fn take_table(
        &mut self,
        source: &RelationRef<'_>,
    ) -> Result<ScanTable<Self::Table>, Self::Error>;
    fn require_base(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
    fn fulltext(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error>;
    fn index<V>(
        &mut self,
        table: &Self::Table,
        primary: u64,
        allowed: impl Fn(&[u8]) -> bool,
        key: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<(Self::Index, V)>, Self::Error>;
}

type GeneratedQuery<'sql, T, I> = (LoweredQuery<'sql, T, I>, ColumnOrigins);

pub fn generate<'sql, C: PlanCatalog>(
    mut node: LogicalPlan<'sql>,
    catalog: &mut C,
    parallel: bool,
) -> Result<GeneratedQuery<'sql, C::Table, C::Index>, C::Error> {
    let mut spec = ProjectionSpec::default();
    let mut count = u64::MAX;
    // Fuse the block's projection with hidden ordering, grouping and window inputs.
    if let LogicalPlan::Limit {
        input,
        count: limit,
    } = node
    {
        count = limit;
        node = *input;
    }
    if let LogicalPlan::Order {
        input,
        keys,
    } = node
    {
        spec.order = keys;
        node = *input;
    }
    if let LogicalPlan::Distinct { input } = node {
        spec.distinct = true;
        node = *input;
    }
    match node {
        LogicalPlan::Aggregate {
            input,
            keys,
            columns,
        } => {
            spec.group_keys = keys;
            spec.projection = columns;
            node = *input;
        }
        LogicalPlan::Project { input, columns } | LogicalPlan::Window { input, columns } => {
            spec.projection = columns;
            node = *input;
        }
        _ => return Err(Unsupported.into()),
    }
    if let LogicalPlan::Filter { input, predicates } = node {
        spec.filter = predicates;
        node = *input;
    }
    if parallel && !matches!(node, LogicalPlan::Scan { .. }) {
        return Err(Unsupported.into());
    }
    match node {
        LogicalPlan::Scan { relation, table } => {
            let mut input = catalog.take_table(&table)?;
            let access = scan(
                &mut spec, relation, &table, &mut input, catalog, parallel,
            )?;
            let lookup_column;
            let ids = match &access {
                AccessStrategy::Fulltext { output, .. } => {
                    lookup_column = [*output];
                    &lookup_column[..]
                }
                _ => &input.slots[..],
            };
            let lowering = Lowering::new(ids);
            let root = PhysicalNode::Scan {
                table: input.handle,
                access: lower::scan_access(access),
            };
            Ok((
                lower::project_query(|call| catalog.aggregate(call), spec, lowering, root, count)?,
                ColumnOrigins::SingleTable(input.origin),
            ))
        }
        LogicalPlan::SubqueryFilter { outer, inner, predicates, test } => {
            let LogicalPlan::Scan { table, .. } = *outer else { return Err(Unsupported.into()) };
            if table.index_hints.is_some() || inner.index_hints.is_some() { return Err(Unsupported.into()); }
            let outer = catalog.take_table(&table)?;
            let inner = catalog.take_table(&inner)?;
            if !outer.ordinary || !inner.ordinary { return Err(Unsupported.into()); }
            catalog.require_base(&outer.handle)?;
            catalog.require_base(&inner.handle)?;
            let mut lowering = Lowering::new(&outer.slots);
            let (predicates, test) = lowering.subquery(&inner.slots, &predicates, &test)?;
            let root = PhysicalNode::SubqueryFilter {
                outer: Box::new(PhysicalNode::Scan {
                    table: outer.handle,
                    access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                }),
                inner: inner.handle, predicates, test,
            };
            Ok((lower::project_query(|call| catalog.aggregate(call), spec, lowering, root, count)?, ColumnOrigins::SingleTable(outer.origin)))
        }
        LogicalPlan::Join { .. } => {
            if access::match_predicate(&spec.filter).is_some() {
                return Err(Unsupported.into());
            }
            let mut inputs = Vec::new();
            while let LogicalPlan::Join {
                left,
                right,
                conditions,
            } = node
            {
                let LogicalPlan::Scan { relation, table } = *right else {
                    return Err(Unsupported.into());
                };
                inputs.push((relation, table, conditions));
                node = *left;
            }
            let LogicalPlan::Scan { table, .. } = node else {
                return Err(Unsupported.into());
            };
            if table.index_hints.is_some() {
                return Err(Unsupported.into());
            }
            let outer = catalog.take_table(&table)?;
            if !outer.ordinary {
                return Err(Unsupported.into());
            }
            catalog.require_base(&outer.handle)?;
            let mut root = PhysicalNode::Scan {
                table: outer.handle,
                access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            };
            let mut slots = vec![outer.slots];
            let mut origins = vec![outer.origin];
            for (relation, table, conditions) in inputs.into_iter().rev() {
                if table.index_hints.is_some() {
                    return Err(Unsupported.into());
                }
                let inner = catalog.take_table(&table)?;
                if !inner.ordinary {
                    return Err(Unsupported.into());
                }
                catalog.require_base(&inner.handle)?;
                let mut probe = None;
                let mut index_probe = None;
                if let Some((outer_key, key)) = access::join_keys(&conditions, relation, |op| catalog.btree_strategy(op))? {
                    let pos = outer_key.relation.0;
                    let column = outer_key.catalog_id().ok_or(Unsupported)?.0;
                    let slot = InputSlot(
                        slots[..pos].iter().map(Vec::len).sum::<usize>()
                            + slots[pos]
                                .iter()
                                .position(|id| *id == column)
                                .ok_or(Unsupported)?,
                    );
                    let primary = inner.origin.primary_key.ok_or(Unsupported)?;
                    if primary == key && outer_key.column_type.sql_type.is_signed_integer() {
                        probe = Some(slot);
                    }
                    index_probe = catalog.index(
                        &inner.handle,
                        primary,
                        |_| true,
                        |id| (id == key).then_some(slot),
                    )?;
                }
                root = if let Some((index, outer_slot)) = index_probe {
                    PhysicalNode::IndexNestedLoopJoin(IndexNestedLoopJoin {
                        outer: Box::new(root),
                        inner: IndexProbe {
                            table: inner.handle,
                            index,
                        },
                        outer_slot,
                    })
                } else {
                    PhysicalNode::NestedLoop {
                        outer: Box::new(root),
                        inner: inner.handle,
                        probe,
                    }
                };
                spec.filter.extend(conditions);
                slots.push(inner.slots);
                origins.push(inner.origin);
            }
            let lowering = Lowering::join(slots.iter().map(Vec::as_slice).collect());
            Ok((
                lower::project_query(|call| catalog.aggregate(call), spec, lowering, root, count)?,
                ColumnOrigins::Relations(origins),
            ))
        }
        LogicalPlan::OneRow => Ok((
            lower::project_query(|call| catalog.aggregate(call), spec, Lowering::new(&[]), PhysicalNode::OneRow, count)?,
            ColumnOrigins::Relations(vec![]),
        )),
        LogicalPlan::Values { cells } => Ok((
            lower::generate_set_values(spec, cells, count)?,
            ColumnOrigins::Relations(vec![]),
        )),
        LogicalPlan::Inline { input, alias, name } => {
            let (child, _) = generate(*input, catalog, false)?;
            let mut plan = lower::project_query(
                |call| catalog.aggregate(call),
                spec,
                Lowering::inline(child.plan.output.len()),
                child.plan.root,
                count,
            )?;
            plan.parameter_types.extend(child.parameter_types);
            Ok((
                plan,
                ColumnOrigins::Relations(vec![ColumnOrigin {
                    alias,
                    table: name,
                    ..Default::default()
                }]),
            ))
        }
        LogicalPlan::ScalarSubquery { input } => {
            let (child, _) = generate(*input, catalog, false)?;
            Ok((
                lower::generate_scalar_subquery(spec.projection, count, child)?,
                ColumnOrigins::Relations(vec![]),
            ))
        }
        _ => Err(Unsupported.into()),
    }
}

fn scan<C: PlanCatalog>(
    spec: &mut ProjectionSpec<'_>,
    relation: RelationIndex,
    source: &RelationRef<'_>,
    input: &mut ScanTable<C::Table>,
    catalog: &mut C,
    parallel: bool,
) -> Result<AccessStrategy<C::Index>, C::Error> {
    let hint = source.index_hints.as_ref();
    if hint.is_some_and(|h| h.multiple) {
        return Err(Unsupported.into());
    }
    let matched = access::match_predicate(&spec.filter);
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
        let access = access::fulltext_search(
            matched,
            &spec.projection,
            relation,
            catalog.fulltext(&input.handle)?,
        )?;
        spec.filter.clear();
        return Ok(access);
    }
    if !input.ordinary {
        return Err(Unsupported.into());
    }
    catalog.require_base(&input.handle)?;
    let allowed = |name: &[u8]| {
        hint.is_none_or(|h| {
            h.names
                .iter()
                .any(|candidate| name_matches(false, candidate, name))
                != h.exclude
        })
    };
    let policy = match hint {
        None => IndexPolicy::Automatic,
        Some(h) if h.force => IndexPolicy::ForceIndex,
        _ if allowed(b"PRIMARY") => IndexPolicy::AllowPrimary,
        _ => IndexPolicy::ExcludePrimary,
    };
    let keys = access::search_keys(&spec.filter, |op| catalog.btree_strategy(op))?;
    Ok(
        match access::read_access(&keys, input.origin.primary_key, policy, |primary| {
            catalog.index(&input.handle, primary, allowed, |id| {
                access::index_search_key(&keys, id)
            })
        })?
        .ok_or(Unsupported)?
        {
            AccessStrategy::Base(PrimaryKeySelection::Full) if parallel => {
                AccessStrategy::ParallelScan
            }
            other => other,
        },
    )
}
