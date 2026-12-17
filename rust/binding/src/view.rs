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

use crate::namespace::LookupError;
use crate::scalar::ExpressionScope;
use std::{cell::RefCell, collections::{hash_map::Entry, HashMap}, rc::Rc};

use parser::{Node, ParseMode, Parsed, SqlMode, StackBounds};

use crate::{
    bind_query_block, catalog::View, namespace::{defer_host_group_checks, Namespace, QueryScope},
    sources::{check_table_alias, query_output_column}, BindingCatalog, RangeTableEntry,
    Query, RelationRef, Expr, OrderParameter, BindingContext, QueryUse, RelationIndex,
    ScopedTable, SourceName, ColumnRef,
};

struct StoredDefinition {
    sql: Vec<u8>,
    parsed: Parsed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteTargetMode {
    AssignColumns,
    DeleteRows,
}

pub(crate) fn has_write_sources(query: &Query<'_>, mode: WriteTargetMode) -> bool {
    let output = Namespace { output: Some(&query.projection), ..Namespace::from_tables(&[]) };
    !query.options.distinct
        && query.grouping.is_none()
        && query.having.is_empty()
        && query.order.is_empty()
        && query.limit.is_none()
        && query.lock.is_none()
        && query.set.is_none()
        && query.subqueries.is_empty()
        && query.common_tables.is_empty()
        && query.named_window_columns.is_empty()
        && query.projection.iter().all(|column| match &column.expression {
            Expr::Column(ColumnRef::Column(reference)) => {
                mode == WriteTargetMode::DeleteRows || !reference.generated
            }
            Expr::Column(ColumnRef::Coalesced { .. }) => false,
            expression => !expression.has_aggregate(&output) && !expression.has_window(&output),
        })
        && !query.relations.is_empty()
        && query.relations.iter().all(|relation| match relation {
            RangeTableEntry::Table(_) => true,
            RangeTableEntry::View { query, .. } => has_write_sources(query, mode),
            _ => false,
        })
}

/// Keeps parsed stored and generated definitions alive for one binding request.
pub struct ViewDefinitions {
    mode: SqlMode,
    bounds: StackBounds,
    entries: RefCell<DefinitionCache>,
    generated: RefCell<Vec<Box<StoredDefinition>>>,
}

type DefinitionCache = Option<HashMap<(catalog_types::Oid, std::num::NonZeroU64), Rc<StoredDefinition>>>;

impl ViewDefinitions {
    pub fn new(mode: SqlMode, bounds: StackBounds) -> Self {
        Self { mode, bounds, entries: RefCell::new(None), generated: RefCell::new(Vec::new()) }
    }

    fn read(&self, view: View) -> Option<&StoredDefinition> {
        let mut entries = self.entries.borrow_mut();
        let definition = match entries.get_or_insert_with(HashMap::new).entry((view.id, view.version)) {
            Entry::Occupied(entry) => {
                let cached = entry.get();
                if cached.sql != view.definition {
                    return None;
                }
                Rc::as_ptr(cached)
            }
            Entry::Vacant(entry) => {
                let bounds = StackBounds { low: self.bounds.low, high: self.bounds.high };
                let parsed = parser::parse(&view.definition, self.mode, ParseMode::Sql, bounds).ok()?;
                if parsed.parameters() != 0 || parsed.is_pl() {
                    return None;
                }
                Rc::as_ptr(entry.insert(Rc::new(StoredDefinition { sql: view.definition, parsed })))
            }
        };
        // SAFETY: Entries are immutable and append-only. Moving their handles never moves the
        // definitions. This owner keeps the allocations alive for the returned borrow.
        drop(entries);
        Some(unsafe { &*definition })
    }

    fn parse_generated(&self, sql: Vec<u8>) -> Option<(&Node, &[u8])> {
        let bounds = StackBounds { low: self.bounds.low, high: self.bounds.high };
        let parsed = parser::parse(&sql, self.mode, ParseMode::Sql, bounds).ok()?;
        if parsed.parameters() != 0 || parsed.is_pl() {
            return None;
        }
        let definition = Box::new(StoredDefinition { sql, parsed });
        let ptr = core::ptr::from_ref(definition.as_ref());
        self.generated.borrow_mut().push(definition);
        // SAFETY: The append-only owner retains the immutable heap allocation until the request ends.
        let definition = unsafe { &*ptr };
        Some((definition.parsed.root(), &definition.sql))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ViewScope<'scope, 'sql> {
    definitions: Option<&'sql ViewDefinitions>,
    ancestor: Option<&'scope ViewAncestor<'scope>>,
}

struct ViewAncestor<'a> {
    id: catalog_types::Oid,
    parent: Option<&'a ViewAncestor<'a>>,
}

impl<'sql> ViewScope<'_, 'sql> {
    pub(crate) fn root(definitions: Option<&'sql ViewDefinitions>) -> Self {
        Self { definitions, ancestor: None }
    }

    pub(crate) fn inside_definition(self) -> bool {
        self.ancestor.is_some()
    }

    pub(crate) fn parse_generated(self, sql: Vec<u8>) -> Option<(&'sql parser::Node, &'sql [u8])> {
        self.definitions?.parse_generated(sql)
    }
}

pub(crate) fn bind_view<'sql, C: BindingCatalog>(
    source: SourceName<'sql>,
    view: View,
    scope: &mut Vec<ScopedTable<'sql>>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<RelationIndex>> {
    let Some(definitions) = frame.view.definitions else {
        return Ok(None);
    };
    if context.creating_view.is_some_and(|target| {
        target.schema == source.schema && target.name == source.name
    }) {
        return Err(crate::diagnostic::unsupported_relation(&source.name, "recursive view definition"));
    }
    let name = source.alias.unwrap_or(&source.name);
    let schema = if context.catalog_types && source.alias.is_some() { &[][..] } else { &source.schema };
    check_table_alias(scope, schema, name, context)?;
    let mut ancestor = frame.view.ancestor;
    while let Some(parent) = ancestor {
        if parent.id == view.id {
            return Err(crate::diagnostic::unsupported_relation(&source.name, "recursive view definition"));
        }
        ancestor = parent.parent;
    }
    let table = RelationRef {
        only: source.only,
        id: view.id,
        version: view.version,
        schema: source.schema,
        name: source.name,
        alias: source.alias.map(std::borrow::Cow::Borrowed),
        schema_explicit: source.schema_explicit,
        index_hints: source.index_hints,
        sampling: source.sampling,
        snapshot: None,
        partitions: None,
    };
    let Some(definition) = definitions.read(view) else {
        return Ok(None);
    };
    let ancestor = ViewAncestor { id: table.id, parent: frame.view.ancestor };
    let context = BindingContext {
        default_schema: &table.schema,
        allow_into: false,
        allow_found_rows: false,
        allow_inserted_values: false,
        values_target: &[],
        order_parameter: OrderParameter::Unsupported,
        ..context
    };
    let query = bind_query_block(
        definition.parsed.root(), &definition.sql, context, catalog,
        frame.depth + 1, frame.deferred_child_checks, None, None,
        ViewScope { definitions: Some(definitions), ancestor: Some(&ancestor) }, QueryUse::Select,
    );
    let Some(query) = (match query {
        Err(error) if matches!(
            error.downcast_ref(),
            Some(LookupError::MissingTable(..) | LookupError::UnknownColumn(..) | LookupError::AmbiguousColumn(..))
        ) => {
            return Err(crate::diagnostic::unsupported_relation(&table.name, "invalid view definition"));
        }
        other => other?,
    }) else {
        return Ok(None);
    };
    defer_host_group_checks(&query, frame.deferred_child_checks);
    let rollup = query
        .grouping
        .as_ref()
        .is_some_and(|grouping| grouping.rollup);
    let columns =
        query.projection.iter().enumerate().map(|(index, output)| {
            query_output_column(output, index, &output.display_name, rollup)
        });
    let Some(columns) = columns.collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    let id = RelationIndex(scope.len());
    scope.push(ScopedTable {
        id,
        relation: RangeTableEntry::View { table, query: Box::new(query) },
        columns,
        has_triggers: false,
        null_extended: false,
    });
    Ok(Some(id))
}
