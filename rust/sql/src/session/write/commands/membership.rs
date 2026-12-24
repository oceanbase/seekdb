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

//! Positive membership against a single materialized key. Plan both sides
//! before opening either scan. Only a declared order survives the CTE fence.
use super::*;
use crate::rows::BindingId;
use crate::select::ReadCatalog;
use optimizer::physical_planner::join::membership::{self, Methods, Path, Producer};
use executor::plan::InputSlot;
use sql_types::{Oid, RowLayout};

pub(in crate::session::write) fn candidate(query: QuerySource<'_>) -> bool {
    let clause = query.node.with_clause();
    let mut defs = clause.definitions();
    if clause.is_recursive() || defs.len() != 1 {
        return false;
    }
    let Some(def) = defs.next() else { return false };
    // A data-modifying definition is always materialized, even when the
    // optional SELECT materialization flag is absent.
    if (!def.materialized && def.query.as_query().is_some()) || def.query.has_command_with() {
        return false;
    }
    let Some(body) = query.node.as_query() else {
        return false;
    };
    if body.sources().len() != 1 || body.projections().len() != 1 {
        return false;
    }
    let Some((_, sub, false)) = body
        .filter()
        .and_then(|f| f.as_node().membership_subquery())
    else {
        return false;
    };
    let Some(sub) = sub.as_query() else {
        return false;
    };
    matches!(sub.sources(),[entry] if entry.as_named_query_table().is_some_and(|t| t.name.as_text()==def.name.as_text()))
}

struct Catalog<'a, 'b, 'c> {
    source: &'a Access<'b>,
    scope: &'a Access<'c>,
    definition: &'a parser::Node,
    main: &'a parser::Node,
}

impl membership::Catalog<BindingId> for Catalog<'_, '_, '_> {
    fn common(&self, table: &BindingId) -> bool {
        table.common_slot() == Some(0)
    }

    fn layout(&self, table: &BindingId) -> Option<RowLayout> {
        Some(self.scope.resolve(table).ok()?.codec().layout().clone())
    }

    fn covering(&self, producer: bool, table: &BindingId, slot: InputSlot) -> Option<Path> {
        let (access, syntax) = if producer {
            (self.source, self.definition)
        } else {
            (self.scope, self.main)
        };
        let rel = access.resolve(table).ok()?;
        let column = rel.codec().columns().get(slot.0)?;
        std::str::from_utf8(&column.name).ok()?;
        let index = access
            .covering_index(table, &[column.id], &[column.id])
            .ok()??;
        if index.fetch_heap || index.positions != [0] {
            return None;
        }
        let info = rel.indexes().iter().find(|i| i.oid == index.storage)?;
        std::str::from_utf8(&info.name).ok()?;
        let [entry] = syntax.as_query()?.sources() else {
            return None;
        };
        let table_name = entry.as_named_query_table()?;
        if let Some(alias) = table_name.alias {
            std::str::from_utf8(alias.as_text()).ok()?;
        }
        let rows = access
            .resolver()
            .ok()?
            .estimated_rows(table.version.oid)
            .ok()?
            .unwrap_or(1000.0);
        Some(Path {
            index: index.storage,
            rows,
        })
    }
}

fn build(
    source: &Access<'_>,
    scope: &Access<'_>,
    query: QuerySource<'_>,
    common: &CommonRows,
    producer: &mut Operation,
    main: &mut optimizer::OptimizedPlan<'_, BindingId, Oid>,
) -> Option<()> {
    let def = query.node.with_clause().definitions().next()?;
    std::str::from_utf8(&common.name).ok()?;
    let [column] = common.columns.as_slice() else {
        return None;
    };
    std::str::from_utf8(&column.name).ok()?;
    let producer = match producer {
        Operation::Read(read) => Producer::Read(read.root_mut()),
        Operation::Write { plan } if !plan.merging => {
            let expr = def.query.default_insert()?.1?;
            expr.column_path()?;
            let ModifyTarget::Table(id) = &plan.target.table else {
                return None;
            };
            let rel = source.resolve(id).ok()?;
            if rel.has_rules || !plan.target.views.is_empty() {
                return None;
            }
            Producer::Insert
        }
        _ => return None,
    };
    let enabled = |key| scope.settings.is_none_or(|(_, s)| s.boolean(key));
    let methods = Methods {
        hash: enabled(variables::Key::EnableHashjoin),
        merge: enabled(variables::Key::EnableMergejoin),
        probe: enabled(variables::Key::EnableNestloop) && enabled(variables::Key::EnableHashagg),
    };
    let catalog = Catalog {
        source,
        scope,
        definition: def.query,
        main: query.node,
    };
    membership::plan(&catalog, methods, &column.descriptor, producer, main)
}

pub(super) fn optimize(
    scope: &Access<'_>,
    query: QuerySource<'_>,
    commands: &mut [Command],
    main: &mut optimizer::OptimizedPlan<'_, BindingId, Oid>,
) -> Option<()> {
    let [first] = commands else { return None };
    let [cte] = scope.common else { return None };
    let source = scope.with_common(&[]);
    source.bindings.replace(mem::take(&mut first.bindings));
    let result = build(&source, scope, query, cte, &mut first.operation, main);
    first.bindings = source.bindings.take();
    result
}
