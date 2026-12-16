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

//! Substitute virtual columns only after view definitions have been expanded.
//! The stored query retains its dependency on the generated column itself.
use query::{
    codec::Oid, AssignmentValue, BoundWrite, Query, RangeTableEntry, SetInput, Source,
    VirtualColumns,
};
use std::collections::BTreeMap;

pub fn expand_virtuals<'a>(
    query: &mut Query<'_>,
    tables: impl Iterator<Item = (Oid, &'a VirtualColumns)>,
) {
    let definitions: BTreeMap<_, _> = tables.filter(|(_, cols)| !cols.is_empty()).collect();
    if !definitions.is_empty() {
        expand(query, &definitions, &mut Vec::new());
    }
}

fn expand<'a>(
    q: &mut Query<'_>,
    definitions: &BTreeMap<Oid, &'a VirtualColumns>,
    scopes: &mut Vec<Vec<Option<&'a VirtualColumns>>>,
) {
    scopes.push(
        q.relations
            .iter()
            .map(|entry| match entry {
                RangeTableEntry::Table(table) => definitions.get(&table.id).copied(),
                _ => None,
            })
            .collect(),
    );
    let mut replace = |var: query::Var, levels: usize| {
        let scope = scopes.iter().rev().nth(levels)?;
        scope.get(var.relation.0)?.as_ref()?.expand(var, levels)
    };
    for target in &mut q.projection {
        target.expression.substitute_columns(&mut replace);
    }
    for predicate in q.filter.iter_mut().chain(&mut q.having) {
        predicate.substitute_columns(&mut replace);
    }
    for (_, source) in &mut q.sources.nodes {
        if let Source::Join { conditions, .. } = source {
            for condition in conditions {
                condition.substitute_columns(&mut replace);
            }
        }
    }
    for key in q
        .order
        .iter_mut()
        .chain(q.grouping.iter_mut().flat_map(|g| &mut g.keys))
    {
        key.expression.substitute_columns(&mut replace);
    }
    for entry in &mut q.relations {
        match entry {
            RangeTableEntry::Derived { query, .. } | RangeTableEntry::View { query, .. } => {
                expand(query, definitions, scopes)
            }
            _ => {}
        }
    }
    for sub in &mut q.subqueries {
        expand(sub, definitions, scopes);
    }
    for cte in &mut q.common_tables {
        expand(&mut cte.query, definitions, scopes);
    }
    if let Some(set) = &mut q.set {
        match &mut set.input {
            SetInput::Compound(branches) => {
                for branch in branches {
                    expand(&mut branch.query, definitions, scopes);
                }
            }
            SetInput::Recursive(branches) => {
                for branch in branches.iter_mut() {
                    expand(branch, definitions, scopes);
                }
            }
            SetInput::Values { .. } => {}
        }
    }
    scopes.pop();
}

pub fn expand_write(write: &mut BoundWrite, columns: &VirtualColumns) {
    if columns.is_empty() {
        return;
    }
    let filter = match write {
        BoundWrite::Update {
            assignments,
            filter,
        } => {
            for assignment in assignments {
                if let AssignmentValue::Scalar(expr) = &mut assignment.value {
                    columns.expand_row(expr);
                }
            }
            filter
        }
        BoundWrite::Delete { filter } => filter,
        BoundWrite::Insert(_) => return,
    };
    for predicate in filter {
        predicate.substitute_columns(&mut |v, levels| columns.expand(v, levels));
    }
}
