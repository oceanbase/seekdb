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

//! Own only the supported bound query forms. Keep range indices, join
//! predicates and correlated references intact across planning attempts.
use super::{
    dependency::{NamedTable, ReadDependency},
    shape::{Candidate, MAX_COLUMNS},
};
use crate::{rows::Access, select::AnalyzedSelect, CompileSettings, PreparedMetadata};
use query::{CommonTableExpr, Query, RangeTableEntry, RelationRef, TargetEntry};
use std::{borrow::Cow, sync::Arc};

const MAX_TABLES: usize = 16;
const MAX_DEPTH: usize = 8;

pub(super) struct CachedRead {
    query: Query<'static>,
    parallel: bool,
    parameters: Vec<Option<sql_types::SqlType>>,
    // Direct scans use the compact single dependency, also shared by literal reads.
    names: Option<Arc<[NamedTable]>>,
}

impl CachedRead {
    pub(super) fn capture(
        read: &AnalyzedSelect<'_, &Access<'_>>, metadata: &PreparedMetadata, candidate: Candidate,
    ) -> Option<Self> {
        let block = matches!(candidate, Candidate::Block | Candidate::Replan);
        let count = read.source_count()?;
        if count > MAX_TABLES { return None; }
        let q = &read.query;
        if block {
            if !reusable(q) || (q.locks_rows() && count != 1) { return None; }
        } else if count != 1 || !q.called_functions().is_empty()
            || q.projection.iter().any(|p| !matches!(p.expression, query::Expr::Column(_)) || p.parameter_template.is_some())
        {
            return None;
        }
        let mut names = Vec::new();
        let query = copy(q, 0, &mut |r| {
            if block {
                names.push(NamedTable::from_reference(r)?);
            }
            Some(())
        })?;
        if block && names.len() != count { return None; }
        let names = block.then(|| Arc::from(names));
        Some(Self { query, names, parallel: read.parallel(), parameters: metadata.parameters.clone() })
    }

    pub(super) fn dependencies(&self, access: &Access<'_>, candidate: Candidate) -> Option<ReadDependency> {
        let names = self.names.as_ref()?;
        if candidate == Candidate::Replan { return Some(ReadDependency::Replan(names.clone())); }
        ReadDependency::block(names, access)
    }

    pub(super) fn revalidate<'a, 'db>(
        &self, access: &'a Access<'db>, dependency: &ReadDependency, settings: CompileSettings, metadata: &PreparedMetadata,
    ) -> error::Result<Option<AnalyzedSelect<'static, &'a Access<'db>>>> {
        if self.parameters != metadata.parameters { return Ok(None); }
        let Some(query) = copy(&self.query, 0, &mut |_| Some(())) else { return Ok(None) };
        AnalyzedSelect::rebind(access, query, dependency.sources(), settings, self.parallel)
    }
}

fn owned(name: &[u8]) -> Cow<'static, [u8]> {
    Cow::Owned(name.to_vec())
}

fn projection(item: &TargetEntry<'_>) -> TargetEntry<'static> {
    TargetEntry {
        sql_type: item.sql_type.clone(), expression: item.expression.clone(),
        source_name: owned(&item.source_name),
        original_name: item.original_name.as_deref().map(owned),
        display_name: owned(&item.display_name),
        from_star: item.from_star, explicit_alias: item.explicit_alias,
        parameter_template: item.parameter_template.clone(),
    }
}

fn relation(entry: &RangeTableEntry<'_>, depth: usize, visit: &mut dyn FnMut(&RelationRef<'_>) -> Option<()>)
    -> Option<RangeTableEntry<'static>>
{
    use RangeTableEntry::{Table, Derived, CommonTable};
    Some(match entry {
        Table(r) if !r.only && !r.shared_binding && !r.returning_image && r.index_hints.is_none()
            && r.snapshot.is_none() && r.sampling.is_none() && r.partitions.is_none() && r.column_labels.is_none() =>
        {
            visit(r)?;
            Table(RelationRef {
                id: r.id, version: r.version, schema: r.schema.clone(), name: r.name.clone(),
                alias: r.alias.as_deref().map(owned), schema_explicit: r.schema_explicit,
                binding: r.binding, shared_binding: false, returning_image: false, only: false,
                index_hints: None, sampling: None, snapshot: None, partitions: None, column_labels: None,
            })
        }
        Derived { joined, query, alias, anonymous_id, column_aliases, snapshot: None, hybrid_search: false, lateral } =>
            Derived {
                joined: *joined, query: Box::new(copy(query, depth + 1, visit)?), alias: owned(alias),
                anonymous_id: *anonymous_id, column_aliases: column_aliases.iter().map(|a| owned(a)).collect(),
                snapshot: None, hybrid_search: false, lateral: *lateral,
            },
        RangeTableEntry::WorkingTable { schema, name, alias } => RangeTableEntry::WorkingTable {
            schema: schema.clone(), name: name.clone(), alias: alias.as_deref().map(owned),
        },
        CommonTable { reference, name, alias } => CommonTable {
            reference: *reference, name: owned(name), alias: alias.as_deref().map(owned),
        },
        _ => return None,
    })
}

fn copy(q: &Query<'_>, depth: usize, visit: &mut dyn FnMut(&RelationRef<'_>) -> Option<()>) -> Option<Query<'static>> {
    if depth > MAX_DEPTH || q.projection.len() > MAX_COLUMNS || !q.warnings.is_empty() || q.options.values_list
        || q.options.row_presence || q.options.straight_join || q.options.calc_found_rows
        || !q.hints.items.is_empty() || !q.hints.name.is_empty() || q.hints.enable_hidden_rowid
        || q.hints.from_collapse_limit.is_some()
    {
        return None;
    }
    Some(Query {
        options: q.options.clone(), hints: Default::default(), lock: q.lock.clone(), lock_targets: q.lock_targets.clone(),
        projection: q.projection.iter().map(projection).collect(),
        relations: q.relations.iter().map(|r| relation(r, depth, visit)).collect::<Option<_>>()?,
        sources: q.sources.clone(), filter: q.filter.clone(),
        named_window_columns: q.named_window_columns.clone(),
        grouping: q.grouping.clone(), having: q.having.clone(), warnings: vec![],
        order: q.order.clone(), limit: q.limit.clone(),
        subqueries: q.subqueries.iter().map(|child| copy(child, depth + 1, visit)).collect::<Option<_>>()?,
        common_tables: q.common_tables.iter().map(|cte| Some(CommonTableExpr {
            materialized: cte.materialized, name: owned(&cte.name),
            query: copy(&cte.query, depth + 1, visit)?,
            column_aliases: cte.column_aliases.iter().map(|a| owned(a)).collect(),
            columns: cte.columns.clone(),
        })).collect::<Option<_>>()?,
        set: match q.set.as_deref() {
            Some(set) => Some(Box::new(copy_set(set, depth + 1, visit)?)),
            None => None,
        },
    })
}

fn copy_set(
    set: &query::SetOperation<'_>, depth: usize, visit: &mut dyn FnMut(&RelationRef<'_>) -> Option<()>,
) -> Option<query::SetOperation<'static>> {
    use query::SetInput;
    let input = match &set.input {
        SetInput::Compound(branches) => SetInput::Compound(branches.iter().map(|branch| {
            Some(query::SetBranch {
                query: copy(&branch.query, depth, visit)?,
                pull_up: branch.pull_up, execution: branch.execution,
            })
        }).collect::<Option<_>>()?),
        SetInput::Recursive(arms, traversal) => SetInput::Recursive(Box::new([
            copy(&arms[0], depth, visit)?, copy(&arms[1], depth, visit)?,
        ]), traversal.clone()),
        SetInput::Values { rows, generated } => SetInput::Values { rows: rows.clone(), generated: generated.clone() },
    };
    Some(query::SetOperation { operator: set.operator, input })
}

// Binding can bake in session state. Restrict reuse to immutable built-ins
// and ordinary table references validated on the executing snapshot.
pub(super) fn reusable(q: &Query<'_>) -> bool {
    use sql_types::postgres::routines::Volatility;
    if q.requires_transaction() || q.contains_volatile_calls()
        || q.called_functions().iter().any(|&id| id >= sql_types::Oid::FIRST_USER)
        || !q.regclass_constants().is_empty()
    {
        return false;
    }
    let mut safe = true;
    q.visit_expressions(&mut |expr| {
        safe &= !expr.exceeds_volatility(Volatility::Immutable);
    });
    safe
}
