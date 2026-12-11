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

use bound_statement::{AnnOrder, BoundTable, RelationId};
use catalog_metadata::{AnnIndex, FulltextIndex, name_matches};
use logical_plan::{LogicalPlan, Unsupported};
use physical_plan::{
    IndexNestedLoopJoin, IndexProbe, PhysicalNode, PrimaryKeySelection, PrimaryScan, RowLimit, ScanAccess,
};
use scalar::InputSlot;

use crate::access::{self, AccessStrategy, IndexPolicy};
use crate::lower::{self, FulltextTables, LoweredQuery, Lowering, LoweringError, ProjectionSpec};

#[derive(Clone, Default)]
pub struct ColumnOrigin {
    pub database: Vec<u8>,
    pub alias: Vec<u8>,
    pub table: Vec<u8>,
    pub primary_key: Option<u64>,
}

pub enum ColumnOrigins {
    SingleTable(ColumnOrigin),
    Relations(Vec<ColumnOrigin>),
}

impl ColumnOrigins {
    pub fn get(&self, relation: Option<RelationId>) -> Option<&ColumnOrigin> {
        match self {
            Self::SingleTable(origin) => Some(origin),
            Self::Relations(origins) => relation.and_then(|RelationId(id)| origins.get(id)),
        }
    }
}

pub struct ScanTable<T> {
    pub handle: T,
    pub slots: Vec<u64>,
    pub origin: ColumnOrigin,
    pub ann_indexes: Vec<AnnIndex>,
    pub ordinary: bool,
    pub fulltext: bool,
}

pub trait PlanCatalog {
    type Table: Clone;
    type Index;
    type Error: From<Unsupported> + From<LoweringError>;

    fn take_table(
        &mut self,
        source: &BoundTable<'_>,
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

pub fn generate<'sql, C: PlanCatalog>(
    mut node: LogicalPlan<'sql>,
    catalog: &mut C,
    parallel: bool,
) -> Result<(LoweredQuery<'sql, C::Table, C::Index>, ColumnOrigins), C::Error> {
    let mut spec = ProjectionSpec::default();
    let mut ann = None;
    // Fuse the block's projection with hidden ordering, grouping and window inputs.
    let limit = if let LogicalPlan::Limit { input, count, offset } = node {
        node = *input;
        Some(RowLimit { count, offset })
    } else {
        None
    };
    if let LogicalPlan::Order {
        input,
        keys,
        approximate,
    } = node
    {
        spec.order = keys;
        ann = approximate;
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
    if (parallel || ann.is_some()) && !matches!(node, LogicalPlan::Scan { .. }) {
        return Err(Unsupported.into());
    }
    match node {
        LogicalPlan::Scan { relation, table } => {
            let mut input = catalog.take_table(&table)?;
            let access = scan(
                &mut spec, ann, relation, &table, &mut input, catalog, parallel,
            )?;
            let lookup_column;
            let ids = match &access {
                AccessStrategy::Ann { output, .. } => {
                    lookup_column = [*output];
                    &lookup_column[..]
                }
                _ => &input.slots[..],
            };
            spec.fulltext_tables = FulltextTables::Scan(relation);
            let mut lowering = Lowering::new(ids);
            let root = PhysicalNode::Scan {
                table: input.handle,
                access: lower::scan_access(access, limit.map_or(u64::MAX, |limit| limit.count), &mut lowering)?,
            };
            Ok((
                lower::project_query(spec, lowering, root, limit, catalog)?,
                ColumnOrigins::SingleTable(input.origin),
            ))
        }
        LogicalPlan::Join {
            left,
            right,
            conditions,
            ..
        } => {
            let (LogicalPlan::Scan { table: outer, relation: outer_relation },
                LogicalPlan::Scan { table: inner, relation: inner_relation }) = (*left, *right)
            else {
                return Err(Unsupported.into());
            };
            if outer.index_hints.is_some() || inner.index_hints.is_some() {
                return Err(Unsupported.into());
            }
            let outer = catalog.take_table(&outer)?;
            let inner = catalog.take_table(&inner)?;
            let primary = inner.origin.primary_key.ok_or(Unsupported)?;
            if outer.origin.primary_key.is_none() || !outer.ordinary || !inner.ordinary {
                return Err(Unsupported.into());
            }
            catalog.require_base(&outer.handle)?;
            catalog.require_base(&inner.handle)?;
            let (outer_key, key) = access::join_keys(&conditions)?;
            let (index, ()) = catalog
                .index(
                    &inner.handle,
                    primary,
                    |_| true,
                    |id| (id == key).then_some(()),
                )?
                .ok_or(Unsupported)?;
            let column = outer_key.catalog_id().ok_or(Unsupported)?.0;
            let outer_slot = InputSlot(
                outer
                    .slots
                    .iter()
                    .position(|id| *id == column)
                    .ok_or(Unsupported)?,
            );
            let root = PhysicalNode::IndexNestedLoopJoin(IndexNestedLoopJoin {
                outer: Box::new(PhysicalNode::Scan {
                    table: outer.handle,
                    access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
                }),
                inner: IndexProbe {
                    table: inner.handle,
                    index,
                },
                outer_slot,
            });
            let mut predicates = conditions;
            predicates.append(&mut spec.filter);
            spec.filter = predicates;
            spec.fulltext_tables = FulltextTables::Join { outer: outer_relation, inner: inner_relation };
            Ok((
                lower::project_query(
                    spec,
                    Lowering::join(&outer.slots, &inner.slots),
                    root,
                    limit,
                    catalog,
                )?,
                ColumnOrigins::Relations(vec![outer.origin, inner.origin]),
            ))
        }
        LogicalPlan::OneRow => Ok((
            lower::project_query(spec, Lowering::new(&[]), PhysicalNode::OneRow, limit, catalog)?,
            ColumnOrigins::Relations(vec![]),
        )),
        LogicalPlan::Values { cells } => Ok((
            lower::generate_set_values(spec, cells, limit)?,
            ColumnOrigins::Relations(vec![]),
        )),
        LogicalPlan::Inline { input, alias, name } => {
            let (child, _) = generate(*input, catalog, false)?;
            let mut plan = lower::project_query(
                spec,
                Lowering::inline(child.plan.output.len()),
                child.plan.root,
                limit,
                catalog,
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
                lower::generate_scalar_subquery(spec.projection, limit, child)?,
                ColumnOrigins::Relations(vec![]),
            ))
        }
        _ => Err(Unsupported.into()),
    }
}

fn scan<C: PlanCatalog>(
    spec: &mut ProjectionSpec<'_>,
    ann: Option<AnnOrder>,
    relation: RelationId,
    source: &BoundTable<'_>,
    input: &mut ScanTable<C::Table>,
    catalog: &mut C,
    parallel: bool,
) -> Result<AccessStrategy<C::Index>, C::Error> {
    let hint = source.index_hints.as_ref();
    if hint.is_some_and(|h| h.multiple) {
        return Err(Unsupported.into());
    }
    let matched = access::match_predicate(&spec.filter);
    if ((ann.is_some() || matched.is_some()) && (hint.is_some() || parallel))
        || (ann.is_some() && spec.distinct)
    {
        return Err(Unsupported.into());
    }
    if let Some(order) = ann {
        if !spec.filter.is_empty() {
            return Err(Unsupported.into());
        }
        return Ok(access::ann_search(
            order,
            &spec.projection,
            relation,
            std::mem::take(&mut input.ann_indexes),
        )?);
    }
    if let Some((position, expression, matched)) = matched {
        if !input.fulltext {
            return Err(Unsupported.into());
        }
        let access = access::fulltext_search(
            matched,
            relation,
            catalog.fulltext(&input.handle)?.iter(),
        )?;
        spec.fulltext = Some(Box::new(expression.clone()));
        spec.filter.remove(position);
        return Ok(AccessStrategy::Fulltext(access));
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
    Ok(
        match access::read_access(&spec.filter, input.origin.primary_key, policy, |primary| {
            catalog.index(&input.handle, primary, allowed, |id| {
                access::index_search_key(&spec.filter, id)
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
