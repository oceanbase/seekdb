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

use sql_types::Oid;
use crate::namespace::LookupError;
use ::sql_types::ColumnDesc;
use catalog_types::ColumnWidth;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ops::Range,
};

use crate::{Source, SourceId, Sources};
use query::{CoalescedColumn, JoinKey};

use parser::{
    query::{DerivedTable, GeneratorTable, HybridSearchTable, JoinConstraint, JsonTable, NamedTable},
    JoinKind, LiteralKind, Node, NodeKind, UnaryOperand,
};

use crate::namespace::{defer_host_group_checks, unique, FullJoinKeys, Namespace, ParentScope, QueryScope, RowColumn};
use crate::predicate::{Comparison, Conditions, Predicate};
use crate::type_rules::comparable_columns;
use crate::{
    append_relation, bind_query_block, ordinary_identifier, read_catalog_tables, source_names,
    table_name_matches, RangeTableEntry, CatalogSnapshot, Column, ColumnScope,
    ColumnVisibility, Expr, OperandInput, TargetEntry, ParameterFacts, BindingContext,
    QueryUse, RelationIndex, Scope, ScopedTable, ColumnRef,
};

#[derive(Clone, Copy)]
pub(crate) enum GeneratedSourceKind {
    View,
    Temp,
    AnonymousView,
    Function,
    Values,
}

impl GeneratedSourceKind {
    pub(crate) fn allocate(
        self,
        mut last_id: i64,
        mut is_taken: impl FnMut(&[u8]) -> bool,
    ) -> Option<(i64, Vec<u8>)> {
        let prefix = match self {
            Self::View => "VIEW",
            Self::Temp => "TEMP",
            Self::AnonymousView => "ANONYMOUS_VIEW",
            Self::Function => "FUNC_TABLE",
            Self::Values => "VALUES_TABLE",
        };
        loop {
            last_id = last_id.checked_add(1)?;
            let name = format!("{prefix}{last_id}").into_bytes();
            if !is_taken(&name) {
                return Some((last_id, name));
            }
        }
    }
}

pub use query::{JsonTableName, JsonTableColumn, BoundJsonTable};

pub(crate) fn bind_json_table_columns(
    table: &Node,
    names_equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Option<Vec<JsonTableColumn<'_>>> {
    use parser::expression::{json_column_kind, json_column_name, json_nested_columns, json_path, json_table_columns};
    use parser::query::identifier_is_quoted;
    use parser::JsonColumnKind;

    fn append<'sql>(
        nodes: &'sql [Node],
        parent: i32,
        output: &mut usize,
        layout: &mut Vec<JsonTableColumn<'sql>>,
        names_equal: &impl Fn(&[u8], &[u8]) -> bool,
    ) -> Option<()> {
        for syntax in nodes {
            let index = layout.len();
            let id = index as i32 + 1;
            let kind = json_column_kind(syntax);
            let (name, name_quoted, name_status) = if kind == JsonColumnKind::Nested {
                (b"".as_slice(), false, JsonTableName::Valid)
            } else {
                let identifier = json_column_name(syntax);
                let name = identifier.as_text();
                let status = if name.is_empty() {
                    JsonTableName::Missing
                } else if name.ends_with(b" ") {
                    JsonTableName::TrailingSpace
                } else if layout.iter().any(|previous| previous.kind != JsonColumnKind::Nested && names_equal(previous.name, name)) {
                    JsonTableName::Duplicate
                } else {
                    JsonTableName::Valid
                };
                (name, identifier_is_quoted(identifier), status)
            };
            let (column_type, width) = if kind == JsonColumnKind::Nested {
                (None, ColumnWidth::Default)
            } else {
                let (descriptor, width) = json_table_column_type(kind, syntax)?;
                (Some(descriptor), width)
            };
            layout.push(JsonTableColumn {
                source: crate::source_range(if kind == JsonColumnKind::Nested {
                    json_path(syntax)
                } else {
                    syntax
                }),
                column_type,
                width,
                id,
                parent,
                output: *output,
                end: index + 1,
                kind,
                name,
                name_quoted,
                name_status,
            });
            if kind == JsonColumnKind::Nested {
                append(json_nested_columns(syntax), id, output, layout, names_equal)?;
                layout[index].end = layout.len();
            } else {
                *output += 1;
            }
        }
        Some(())
    }

    let mut layout = Vec::new();
    let mut next_output = 0;
    append(
        json_table_columns(table),
        0,
        &mut next_output,
        &mut layout,
        &names_equal,
    )?;
    Some(layout)
}

fn coalesced_column_type(
    left: &ColumnRef,
    right: &ColumnRef,
    context: BindingContext<'_>,
) -> Option<(ColumnDesc, ColumnWidth)> {
    let mut output = left.descriptor().clone();
    let other = right.descriptor();
    let width = left.width().widest(right.width(), &output.sql_type);
    if context.catalog_types {
        output.sql_type = query::common_result_type(
            Some(output.sql_type), Some(other.sql_type.clone()),
        )?;
    } else {
        crate::set::widen_string(&mut output.sql_type, &other.sql_type);
    }
    output.nullable |= other.nullable;
    Some((output, width))
}

pub(crate) struct SourceInput<'sql> {
    names: Vec<NamedTable<'sql>>,
    leaves: usize,
    nodes: Vec<(SourceId, SourceInputNode<'sql>)>,
    roots: Vec<SourceId>,
    needs_rows: bool,
    lateral_limits: Vec<LateralLimit>,
}

// A RIGHT or FULL join exposes its left input during name resolution,
// but a function or LATERAL subquery in its right input cannot read it.
// An earlier comma item remains available on both sides.
pub(crate) struct LateralLimit {
    left: Range<usize>,
    right: Range<usize>,
}

impl LateralLimit {
    pub(crate) fn blocks(&self, source: usize, reader: usize) -> bool {
        self.right.contains(&reader) && self.left.contains(&source)
    }
}

pub(crate) struct BoundFrom<'sql> {
    pub(crate) scope: crate::RangeTable<'sql>,
    pub(crate) sources: Sources,
    pub(crate) row: Option<JoinRow>,
}

enum SourceInputNode<'sql> {
    Table { image: bool, aliases: &'sql [Node] },
    Derived(DerivedTable<'sql>, Option<LateralPrefix>),
    HybridSearch(HybridSearchTable<'sql>),
    Values(&'sql [Node]),
    Generator(GeneratorTable<'sql>),
    JsonTable(JsonTable<'sql>),
    Join(JoinInput<'sql>),
}

struct JoinInput<'sql> {
    kind: JoinKind,
    left: SourceId,
    right: SourceId,
    tables: Range<usize>,
    left_tables: Range<usize>,
    right_tables: Range<usize>,
    constraint: ConstraintInput<'sql>,
}

enum ConstraintInput<'sql> {
    On(Conditions<'sql>),
    Using(&'sql [Node], Option<&'sql [u8]>),
    Natural,
}

enum Visit<'sql> {
    Enter(&'sql Node, usize),
    FinishJoin(SourceId, JoinKind, ConstraintInput<'sql>, bool),
}

struct Subtree {
    id: SourceId,
    first_table: usize,
}

struct LateralPrefix {
    roots: usize,
    tables_before_root: usize,
    first_visible: usize,
    siblings: Vec<SourceId>,
}

struct LateralScope {
    row: Option<JoinRow>,
    hidden_tables: Option<(usize, usize)>,
}

#[derive(Default)]
pub(crate) struct JoinRow {
    pub(crate) columns: Vec<RowColumn>,
    pub(crate) full_keys: Vec<FullJoinKeys>,
    star_merges: HashMap<Vec<u8>, ColumnRef>,
    joined: bool,
}

impl JoinRow {
    fn from_table(table: &ScopedTable<'_>) -> Self {
        Self {
            columns: table
                .columns
                .iter()
                .map(|column| RowColumn {
                    source: table.id,
                    using_aliases: Vec::new(),
                    name: column.name.clone(),
                    value: ColumnRef::Column(table.column_ref(column)),
                    star_value: ColumnRef::Column(table.column_ref(column)),
                    visible: column.visibility == ColumnVisibility::Visible,
                })
                .collect(),
            ..Self::default()
        }
    }

    fn using_value(
        &self, name: &[u8], catalog: &impl crate::BindingCatalog,
    ) -> Result<ColumnRef, LookupError> {
        unique(
            self.columns
                .iter()
                .filter(|column| catalog.identifier_names_equal(&column.name, name))
                .map(|column| column.value.clone()),
            || name.to_vec(),
            ColumnScope::From,
            None,
        )
    }

    fn extend_null(&mut self) {
        for column in &mut self.columns {
            column.value.extend_null();
            column.star_value.extend_null();
        }
        for value in self.star_merges.values_mut() {
            value.extend_null();
        }
    }
}

struct JoinRows {
    rows: Vec<Option<JoinRow>>,
    next_coalesced: usize,
}

impl JoinRows {
    fn visible_prefix(&self, roots: &[SourceId], siblings: &[SourceId]) -> JoinRow {
        let mut prefix = JoinRow::default();
        for source in roots.iter().chain(siblings) {
            let row = self.rows[source.0].as_ref().expect("visible join row");
            prefix.columns.extend_from_slice(&row.columns);
            prefix.full_keys.extend_from_slice(&row.full_keys);
        }
        prefix
    }

    fn finish(mut self, roots: &[SourceId], independent: bool, names_equal: impl Fn(&[u8], &[u8]) -> bool) -> JoinRow {
        let mut root_rows = Vec::with_capacity(roots.len());
        let mut overrides = HashMap::new();
        let mut unicode_keys = false;
        for root in roots {
            let mut row = self.rows[root.0].take().expect("root output");
            if independent {
                // Each PostgreSQL FROM item contributes its own merged keys.
                // Equal USING names in a sibling join are unrelated.
                root_rows.push(row);
                continue;
            }
            unicode_keys |= row.star_merges.keys().any(|name| !name.is_ascii())
                || row.columns.iter().any(|column| !column.name.is_ascii());
            for (name, value) in row.star_merges.drain() {
                set_star_merge(&mut overrides, name, value, unicode_keys, &names_equal);
            }
            root_rows.push(row);
        }
        let mut combined = JoinRow::default();
        for mut row in root_rows {
            if row.joined && !overrides.is_empty() {
                // Bare stars of joined roots reuse coalesced keys from the joined roots in FROM order.
                for column in &mut row.columns {
                    let value = if unicode_keys {
                        overrides.iter().find_map(|(name, value)| names_equal(name, &column.name).then_some(value))
                    } else {
                        overrides.get(&column.name.to_ascii_lowercase())
                    };
                    if let Some(value) = value {
                        column.star_value = value.clone();
                    }
                }
            }
            combined.columns.append(&mut row.columns);
            combined.full_keys.append(&mut row.full_keys);
        }
        combined
    }
}

impl<'sql> SourceInput<'sql> {
    pub(crate) fn read(
        roots: &'sql [Node],
        context: BindingContext<'_>,
        allow_table_options: bool,
    ) -> Option<Self> {
        let mut input = Self {
            names: Vec::new(),
            leaves: 0,
            nodes: Vec::new(),
            roots: Vec::with_capacity(roots.len()),
            needs_rows: false,
            lateral_limits: Vec::new(),
        };
        let mut next_id = 0;
        let mut pending = Vec::new();
        let mut completed = Vec::new();
        for root in roots {
            let tables_before_root = input.leaves;
            pending.push(Visit::Enter(root, 0));
            while let Some(visit) = pending.pop() {
                match visit {
                    Visit::Enter(node, visible) => {
                        let id = SourceId(next_id);
                        next_id += 1;
                        if let Some(table) = node.as_named_query_table()
                            .filter(|table| allow_table_options
                                || (table.index_hints.is_empty() && table.sampling.is_none()
                                    && table.snapshot.is_none()))
                        {
                            completed.push(Subtree {
                                id,
                                first_table: input.leaves,
                            });
                            input.leaves += 1;
                            input.names.push(table);
                            input.nodes.push((id, SourceInputNode::Table {
                                image: node.returning_image().is_some(),
                                aliases: table.columns,
                            }));
                        } else if let Some(rows) = node.as_values_rows() {
                            completed.push(Subtree { id, first_table: input.leaves });
                            input.leaves += 1;
                            input.nodes.push((id, SourceInputNode::Values(rows)));
                        } else if let Some(table) = node.as_generator_table()
                            .filter(|table| table.function_source || table.alias.is_some() || context.generated_source_sequence.is_some())
                        {
                            completed.push(Subtree { id, first_table: input.leaves });
                            input.leaves += 1;
                            input.nodes.push((id, SourceInputNode::Generator(table)));
                        } else if let Some(table) = node.as_json_table() {
                            completed.push(Subtree { id, first_table: input.leaves });
                            input.leaves += 1;
                            input.nodes.push((id, SourceInputNode::JsonTable(table)));
                        } else if let Some(table) = node.as_hybrid_search_table().filter(|_| allow_table_options) {
                            completed.push(Subtree { id, first_table: input.leaves });
                            input.leaves += 1;
                            input.nodes.push((id, SourceInputNode::HybridSearch(table)));
                        } else if let Some(table) = node.as_derived_table()
                            .filter(|table| allow_table_options || table.snapshot.is_none())
                        {
                            // Completed operands on the active join spine
                            // include every preceding CROSS JOIN sibling,
                            // each with its own merged USING row.
                            let lateral = table.lateral.then(|| LateralPrefix {
                                roots: input.roots.len(),
                                tables_before_root,
                                first_visible: completed.get(visible).map_or(input.leaves, |s| s.first_table),
                                siblings: completed[visible..].iter().map(|s| s.id).collect(),
                            });
                            completed.push(Subtree { id, first_table: input.leaves });
                            input.leaves += 1;
                            input.nodes.push((id, SourceInputNode::Derived(table, lateral)));
                        } else {
                            let join = node.as_joined_table()?;
                            let inherits_prefix = context.catalog_types || matches!(join.kind, JoinKind::Inner | JoinKind::Left);
                            // A LATERAL source inside a joined left subtree binds
                            // to its own siblings. Moving that subtree behind an
                            // unrelated RIGHT input invalidates its range ordinals.
                            let right_first = !context.catalog_types && join.kind == JoinKind::Right
                                && (join.right.has_lateral_source()
                                    || join.left.as_joined_table().is_none() && join.left.has_lateral_source());
                            // The output row keeps SQL column order when source binding is reversed.
                            input.needs_rows |= right_first;
                            let constraint = match join.constraint {
                                JoinConstraint::None => ConstraintInput::On(Conditions::default()),
                                JoinConstraint::On(node) => {
                                    ConstraintInput::On(Conditions::read(Some(node), context)?)
                                }
                                JoinConstraint::Using(names) => {
                                    if !names.iter().all(|name| ordinary_identifier(name.as_text())
                                        || (context.unicode_column_names && crate::unicode_identifier(name.as_text())))
                                    {
                                        return None;
                                    }
                                    input.needs_rows = true;
                                    ConstraintInput::Using(names, join.using_alias.map(Node::as_text))
                                }
                                JoinConstraint::Natural => {
                                    input.needs_rows = true;
                                    ConstraintInput::Natural
                                }
                            };
                            let (first, second) = if right_first { (join.right, join.left) } else { (join.left, join.right) };
                            // A nested lateral input can read left operands
                            // from enclosing inner and left joins. Its ON
                            // clause still has a separate local namespace.
                            let start = if inherits_prefix { visible } else { completed.len() };
                            pending.push(Visit::FinishJoin(id, join.kind, constraint, right_first));
                            pending.push(Visit::Enter(second, start));
                            // The first operand of a nested join inherits the
                            // enclosing LATERAL prefix. Its own ON namespace
                            // is still limited to the two joined operands.
                            pending.push(Visit::Enter(first, if right_first { start } else { visible }));
                        }
                    }
                    Visit::FinishJoin(id, kind, constraint, right_first) => {
                        let second = completed.pop().expect("second join input");
                        let first = completed.pop().expect("first join input");
                        let first_tables = first.first_table..second.first_table;
                        let second_tables = second.first_table..input.leaves;
                        let (left, right, left_tables, right_tables) = if right_first {
                            (second.id, first.id, second_tables, first_tables)
                        } else {
                            (first.id, second.id, first_tables, second_tables)
                        };
                        if context.catalog_types && matches!(kind, JoinKind::Right | JoinKind::Full) {
                            input.lateral_limits.push(LateralLimit {
                                left: left_tables.clone(),
                                right: right_tables.clone(),
                            });
                        }
                        input.nodes.push((
                            id,
                            SourceInputNode::Join(JoinInput {
                                kind,
                                left,
                                right,
                                tables: first.first_table..input.leaves,
                                left_tables,
                                right_tables,
                                constraint,
                            }),
                        ));
                        completed.push(Subtree {
                            id,
                            first_table: first.first_table,
                        });
                    }
                }
            }
            input.roots.push(completed.pop().expect("FROM root").id);
        }
        Some(input)
    }

    pub(crate) fn bind<C: CatalogSnapshot + ParameterFacts>(
        self,
        frame: QueryScope<'_, 'sql>,
        context: BindingContext<'_>,
        catalog: &C,
        write_target: bool,
    ) -> error::Result<Option<BoundFrom<'sql>>> {
        let count = self.leaves;
        let Some(named): Option<Vec<_>> = self.names.into_iter().map(|table| {
            let source = source_names(table, context)?;
            let name = table.name.as_text();
            let cte = if table.schema.is_none() {
                frame.ctes.and_then(|ctes| ctes.find(name, context))
            } else {
                None
            };
            Some((source, name, cte, table.snapshot, table.partitions, table.sampling.filter(|s|parser::query::is_table_sample(s))))
        }).collect() else {
            return Ok(None);
        };
        let mut lookups = read_catalog_tables(
            named.iter().filter_map(|(source, _, cte, _, _, _)| cte.is_none().then_some(source)),
            catalog,
            frame.view.inside_definition(),
            context.hidden_rowid_visible,
        ).into_iter();
        let mut named = named.into_iter();
        let mut scope = crate::RangeTable::with_capacity(count);
        let mut nodes = Vec::with_capacity(self.nodes.len());
        let mut rows = self.needs_rows.then(|| JoinRows {
            rows: (0..self.nodes.len()).map(|_| None).collect(),
            next_coalesced: 0,
        });
        for (id, node) in self.nodes {
            // Each JOIN operand contributes a namespace only once its
            // subtree is complete. During binding, a LATERAL item may see
            // names from both sides and report an ambiguous reference.
            scope.joined_input = context.catalog_types
                && self.roots.binary_search_by_key(&id.0, |root| root.0).is_err();
            let source = match node {
                SourceInputNode::Table { image, aliases } => {
                    let (source, name, cte, snapshot, partitions, sampling) = named.next().expect("named FROM source");
                    let relation = if let Some((reference, columns)) = cte {
                        if sampling.is_some() || source.index_hints.is_some() || snapshot.is_some() || !partitions.is_empty() {
                            return Ok(None);
                        }
                        let relation = match reference {
                            crate::cte::CteReference::Definition(reference) => {
                                RangeTableEntry::CommonTable { reference, name: name.into(), alias: source.alias.map(Into::into) }
                            }
                            crate::cte::CteReference::WorkingTable => RangeTableEntry::WorkingTable {
                                schema: source.schema,
                                name: source.name,
                                alias: source.alias.map(Into::into),
                            },
                        };
                        check_table_alias(&scope, relation.schema(), relation.visible_name(), context)?;
                        scope.register(relation, columns.to_vec())
                    } else {
                        let lookup = lookups.next().expect("catalog lookup for FROM table");
                        let relation = match lookup {
                            Ok(crate::catalog::RelationLookup::View(view)) => {
                                crate::view::bind_view(source, view, &mut scope, frame, context, catalog)
                            }
                            other => append_relation(&mut scope, source, other, context),
                        };
                        let Some(relation) = relation?
                        else {
                            return Ok(None);
                        };
                        if crate::bind_source_partitions(&mut scope[relation.0].relation, partitions, catalog).is_none() {
                            return Ok(None);
                        }
                        if let Some(snapshot) = snapshot {
                            frame.deferred_child_checks.set(true);
                            let Some(snapshot) = bind_snapshot(snapshot, context, catalog)? else {
                                return Ok(None);
                            };
                            match &mut scope[relation.0].relation {
                                RangeTableEntry::Table(table) | RangeTableEntry::View { table, .. } => {
                                    table.snapshot = Some(Box::new(snapshot));
                                }
                                _ => unreachable!("catalog relation"),
                            }
                        }
                        relation
                    };
                    if let Some(syntax) = sampling {
                        let RangeTableEntry::Table(table) = &mut scope[relation.0].relation else {
                            return Err(sql_error::unsupported());
                        };
                        table.sampling = Some(bind_table_sample(syntax,frame,context,catalog)?);
                    }
                    if !aliases.is_empty() {
                        let table = &mut scope[relation.0];
                        // Rename the visible prefix in this scope only. Keep the
                        // catalog column IDs and skip internal columns.
                        let mut visible = table.columns.iter_mut()
                            .filter(|column| column.visibility == ColumnVisibility::Visible);
                        for (index, alias) in aliases.iter().enumerate() {
                            let Some(column) = visible.next() else {
                                return Err(crate::diagnostic::alias_width(
                                    table.relation.visible_name(), index, aliases.len(), false,
                                ));
                            };
                            column.name = alias.as_text().to_vec();
                        }
                        if context.retain_column_labels {
                            if let RangeTableEntry::Table(source) = &mut table.relation {
                                let names = table.columns.iter()
                                    .filter(|column| column.visibility == ColumnVisibility::Visible)
                                    .zip(aliases)
                                    .map(|(column, alias)| (column.id, alias.as_text()))
                                    .collect();
                                source.column_labels = Some(Box::new(query::ColumnLabels { names }));
                            }
                        }
                    }
                    if image {
                        if let RangeTableEntry::Table(reference) = &mut scope[relation.0].relation {
                            reference.returning_image = true;
                        }
                        scope[relation.0].qualified_only = true;
                        scope[relation.0].null_extended = true;
                    }
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(if image { JoinRow::default() } else { JoinRow::from_table(&scope[relation.0]) });
                    }
                    Source::Table(relation)
                }
                SourceInputNode::Values(syntax) => {
                    let Some((mut value_table, columns)) = crate::values::bind_values_table(syntax, context, catalog)? else {
                        return Ok(None);
                    };
                    if let Some(sequence) = context.generated_source_sequence {
                        let Some((id, name)) = allocate_scoped_source_name(GeneratedSourceKind::Values, sequence, &scope) else {
                            return Ok(None);
                        };
                        let RangeTableEntry::Values { generated, .. } = &mut value_table else { unreachable!() };
                        *generated = Some((id, name));
                    }
                    let relation = scope.register(value_table, columns);
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(JoinRow::from_table(&scope[relation.0]));
                    }
                    Source::Table(relation)
                }
                SourceInputNode::Generator(table) => {
                    let input = if table.function_source {
                        OperandInput::read(table.argument, context)
                    } else {
                        generator_argument(table.argument, context)
                    };
                    let Some(input) = input else { return Ok(None) };
                    // PostgreSQL function arguments can refer to preceding FROM items.
                    let previous = if table.function_source { &scope[..] } else { &[] };
                    // Completed joins replace their two input rows. A function
                    // sees the merged USING columns of that visible prefix.
                    let prefix = rows.as_ref().filter(|_| table.function_source).map(|rows| {
                        let mut prefix = JoinRow::default();
                        for row in rows.rows.iter().flatten() {
                            prefix.columns.extend_from_slice(&row.columns);
                            prefix.full_keys.extend_from_slice(&row.full_keys);
                        }
                        prefix
                    });
                    let mut namespace = Namespace {
                        query: Some(frame),
                        write_target,
                        lateral_limits: &self.lateral_limits,
                        ..Namespace::from_tables(previous)
                    };
                    if let Some(prefix) = &prefix {
                        namespace.rows = Some([&prefix.columns, &[]]);
                        namespace.full_keys = &prefix.full_keys;
                    }
                    let Some(mut argument) = input.bind(&namespace, context, ColumnScope::From, catalog)? else {
                        return Ok(None);
                    };
                    if table.function_source {
                        bind_function_columns(&mut argument, table.columns,
                            catalog.builtins().ok_or_else(sql_error::unsupported)?)?;
                    }
                    let sql_type = if table.function_source {
                        bind_record_columns(&table, &mut argument, catalog)?;
                        argument.sql_type().ok_or_else(sql_error::unsupported)?
                    } else {
                        sql_types::postgres::Oid::INT8.sql_type()
                    };
                    let (alias, generated_id) = if let Some(alias) = table.alias {
                        let alias = alias.as_text();
                        if !ordinary_identifier(alias) {
                            return Ok(None);
                        }
                        check_table_alias(&scope, &[], alias, context)?;
                        (Cow::Borrowed(alias), None)
                    } else if table.function_source {
                        (Cow::Borrowed(table.name), None)
                    } else {
                        let Some((id, name)) = context.generated_source_sequence.and_then(|sequence| {
                            allocate_scoped_source_name(GeneratedSourceKind::Function, sequence, &scope)
                        }) else { return Ok(None) };
                        (Cow::Owned(name), Some(id))
                    };
                    let fields = argument.output_fields();
                    let width = fields.len().max(1) + usize::from(table.ordinality);
                    if table.columns.len() > width { return Err(sql_error::unsupported()); }
                    let mut columns = Vec::with_capacity(width);
                    for i in 0..width {
                        let default = if table.function_source { alias.as_ref() } else { b"COLUMN_VALUE" };
                        let (name, ty) = if table.ordinality && i + 1 == width {
                            (b"ordinality".as_slice(), sql_types::postgres::Oid::INT8.sql_type())
                        } else if let Some((name, oid)) = fields.get(i) {
                            let types = catalog.builtins().ok_or_else(sql_error::unsupported)?;
                            (name.as_bytes(), types.declaration(*oid)?)
                        } else {
                            argument.scan_record_fields().and_then(|fields| fields.get(i))
                                .map(|(name, ty)| (name.as_bytes(), ty.clone()))
                                .unwrap_or_else(|| fields.get(i).map_or((default, sql_type.clone()),
                                |(name, ty)| (name.as_bytes(), ty.sql_type())))
                        };
                        columns.push(Column {
                            width:catalog_types::ColumnWidth::Default,
                            id: i as u64,
                            name: match table.columns.get(i) {
                                Some(column) => column.as_text().to_vec(),
                                None if name.is_empty() && fields.len() == 1 => default.to_vec(),
                                None if name.is_empty() => format!("column{}", i + 1).into_bytes(),
                                None => name.to_vec(),
                            },
                            visibility: ColumnVisibility::Visible,
                            generated: false,
                            not_null_for_read: false,
                            auto_increment: false,
                            column_type:crate::overload::column_type(ty,true)?,
                        });
                    }
                    let relation = scope.register(RangeTableEntry::Generator {
                            columns: columns.iter().map(|c| c.name.clone()).collect(),
                            cast: table.argument.kind() == parser::NodeKind::Cast,
                            argument,
                            alias,
                            name: table.name,
                            generated_id,function_source:table.function_source,ordinality:table.ordinality,
                        },
                        columns);
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(JoinRow::from_table(&scope[relation.0]));
                    }
                    Source::Table(relation)
                }
                SourceInputNode::JsonTable(table) => {
                    let Some((relation, columns)) = bind_json_table_source(table, &scope, frame, context, catalog)? else {
                        return Ok(None);
                    };
                    let relation_index = scope.register(relation, columns);
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(JoinRow::from_table(&scope[relation_index.0]));
                    }
                    Source::Table(relation_index)
                }
                SourceInputNode::Derived(table, prefix) => {
                    let lateral_scope = prefix.map(|prefix| {
                        let start = prefix.tables_before_root;
                        let end = prefix.first_visible;
                        LateralScope {
                            row: rows.as_ref().map(|rows| rows.visible_prefix(
                                &self.roots[..prefix.roots], &prefix.siblings,
                            )),
                            hidden_tables: (start < end).then_some((start, end)),
                        }
                    });
                    let Some(relation) = bind_derived_table(
                        table, &mut scope, lateral_scope.as_ref(), frame, context, catalog,
                        write_target, &self.lateral_limits,
                    )? else {
                        return Ok(None);
                    };
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(JoinRow::from_table(&scope[relation.0]));
                    }
                    Source::Table(relation)
                }
                SourceInputNode::HybridSearch(table) => {
                    let Some(relation) = bind_hybrid_search_table(table, &mut scope, frame, context, catalog)?
                    else {
                        return Ok(None);
                    };
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(JoinRow::from_table(&scope[relation.0]));
                    }
                    Source::Table(relation)
                }
                SourceInputNode::Join(join) => {
                    if context.catalog_types {
                        check_join_aliases(&scope[join.left_tables.clone()], &scope[join.right_tables.clone()], context)?;
                        if !scope.joined_input {
                            check_join_aliases(&scope[..join.tables.start], &scope[join.tables.clone()], context)?;
                        }
                    }
                    let Some(source) =
                        join.bind(id, &mut scope, rows.as_mut(), frame, context, catalog)?
                    else {
                        return Ok(None);
                    };
                    source
                }
            };
            nodes.push((id, source));
        }
        let row = rows.map(|rows| rows.finish(&self.roots, context.catalog_types, |left, right| {
            catalog.identifier_names_equal(left, right)
        }));
        Ok(Some(BoundFrom {
            scope,
            sources: Sources {
                nodes,
                roots: self.roots,
            },
            row,
        }))
    }
}

fn allocate_scoped_source_name(
    kind: GeneratedSourceKind,
    sequence: &std::cell::Cell<i64>,
    scope: &Scope<'_>,
) -> Option<(i64, Vec<u8>)> {
    let result = kind.allocate(sequence.get(), |candidate| {
        scope.iter().any(|table| table.relation.visible_name().eq_ignore_ascii_case(candidate))
    })?;
    sequence.set(result.0);
    Some(result)
}

fn bind_derived_table<'sql, C: CatalogSnapshot + ParameterFacts>(
    table: DerivedTable<'sql>,
    scope: &mut crate::RangeTable<'sql>,
    lateral: Option<&LateralScope>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
    write_target: bool,
    lateral_limits: &[LateralLimit],
) -> error::Result<Option<RelationIndex>> {
    let alias = table.alias.map(Node::as_text);
    if alias.is_some_and(|name| !crate::supported_identifier(name)) {
        return Ok(None);
    }
    let row = lateral.and_then(|scope| scope.row.as_ref());
    let lateral_scope = Namespace {
        write_target,
        lateral_limits,
        query: Some(frame),
        hidden_tables: lateral.and_then(|scope| scope.hidden_tables),
        rows: row.map(|row| [row.columns.as_slice(), &[]]),
        full_keys: row.map_or(&[], |row| row.full_keys.as_slice()),
        ..Namespace::from_tables(scope)
    };
    let parent = if table.lateral {
        Some(ParentScope { namespace: &lateral_scope, location: ColumnScope::From, lateral: true })
    } else {
        frame.parent
    };
    let Some(query) = bind_query_block(
        table.query, frame.original_sql, context, catalog, frame.depth + 1,
        frame.deferred_child_checks, parent, frame.ctes, frame.view, QueryUse::Derived,
    ).map_err(|error| {
        if table.lateral || !context.catalog_types { return error; }
        crate::namespace::hidden_source(error, table.query, &lateral_scope, context, catalog)
    })? else {
        return Ok(None);
    };
    defer_host_group_checks(&query, frame.deferred_child_checks);
    let snapshot = if let Some(snapshot) = table.snapshot {
        frame.deferred_child_checks.set(true);
        let Some(snapshot) = bind_snapshot(snapshot, context, catalog)? else {
            return Ok(None);
        };
        Some(Box::new(snapshot))
    } else {
        None
    };
    let aliases = table.columns.iter().map(Node::as_text).collect();
    append_derived_table(query, alias, aliases, snapshot, false, table.lateral, table.joined, scope, context)
}

fn bind_hybrid_search_table<'sql, C: CatalogSnapshot + ParameterFacts>(
    table: HybridSearchTable<'sql>,
    scope: &mut crate::RangeTable<'sql>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<RelationIndex>> {
    let alias = table.alias.map(Node::as_text);
    if frame.view.inside_definition() || alias.is_some_and(|name| !ordinary_identifier(name)) {
        return Ok(None);
    }
    let Some(sql) = catalog.generate_hybrid_query(table.source) else { return Ok(None) };
    let Some((syntax, sql)) = frame.view.parse_generated(sql) else { return Ok(None) };
    frame.deferred_child_checks.set(true);
    let generated = BindingContext {
        allow_into: false,
        allow_found_rows: false,
        allow_inserted_values: false,
        hidden_rowid_visible: true,
        ..context
    };
    let Some(query) = bind_query_block(
        syntax, sql, generated, catalog, frame.depth + 1,
        frame.deferred_child_checks, None, frame.ctes, frame.view, QueryUse::Select,
    )? else { return Ok(None) };
    append_derived_table(query, alias, Vec::new(), None, true, false, false, scope, context)
}

fn append_derived_table<'sql>(
    query: crate::Query<'sql>,
    alias: Option<&'sql [u8]>,
    aliases: Vec<&'sql [u8]>,
    snapshot: Option<Box<Expr>>,
    hybrid_search: bool,
    lateral: bool,
    joined: bool,
    scope: &mut crate::RangeTable<'sql>,
    context: BindingContext<'_>,
) -> error::Result<Option<RelationIndex>> {
    if !aliases.is_empty() && aliases.len() != query.projection.len() {
        if !context.catalog_types {
            return Err(crate::diagnostic::query_width());
        }
        if aliases.len() > query.projection.len() {
            return Err(crate::diagnostic::alias_width(
                alias.unwrap_or_default(), query.projection.len(), aliases.len(), joined,
            ));
        }
    }
    let rollup = query.grouping.as_ref().is_some_and(|grouping| grouping.rollup);
    let output_names = query.projection.iter().enumerate().map(|(index, output)| {
        aliases.get(index).copied().unwrap_or(&output.display_name)
    });
    let mut names = OutputNames::new(output_names.clone(), context);
    let mut columns = Vec::with_capacity(query.projection.len());
    for (index, (output, name)) in query.projection.iter().zip(output_names).enumerate() {
        if std::str::from_utf8(name).is_err() {
            return Ok(None);
        }
        // PostgreSQL derives a row type by position. A repeated label is
        // legal until a reference needs a unique attribute with that name.
        if !context.catalog_types && !names.insert(name) {
            return Err(crate::diagnostic::duplicate_column(name));
        }
        let Some(column) = query_output_column(output, index, name, rollup) else {
            return Ok(None);
        };
        columns.push(column);
    }
    let (alias, anonymous_id) = if let Some(alias) = alias {
        check_table_alias(scope, &[], alias, context)?;
        (Cow::Borrowed(alias), None)
    } else if let Some(sequence) = context.anonymous_view_sequence {
        let Some((id, name)) =
            allocate_scoped_source_name(GeneratedSourceKind::AnonymousView, sequence, scope)
        else {
            return Ok(None);
        };
        (Cow::Owned(name), Some(id))
    } else {
        (Cow::Borrowed(&[][..]), None)
    };
    let id = scope.register(RangeTableEntry::Derived {
            joined,
            query: Box::new(query),
            alias,
            anonymous_id,
            column_aliases: aliases.into_iter().map(Into::into).collect(),
            snapshot,
            hybrid_search,
            lateral,
        },
        columns);
    Ok(Some(id))
}

fn bind_snapshot<C: CatalogSnapshot + ParameterFacts>(
    syntax: &Node,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<Expr>> {
    use crate::OperandInput;

    if let Some(name) = syntax.user_variable_reference() {
        return Ok((context.creating_view.is_none() && !context.view_definition)
            .then(|| Expr::UserVariable(name.to_vec())));
    }
    if let Some(input) = OperandInput::read(syntax, context).filter(OperandInput::is_constant) {
        return input.bind(&Namespace::from_tables(&[]), context, ColumnScope::From, catalog);
    }
    Ok(None)
}

fn check_join_aliases(left: &Scope<'_>, right: &Scope<'_>, context: BindingContext<'_>) -> error::Result<()> {
    for table in right {
        let relation = &table.relation;
        let schema = if crate::is_unaliased_relation(relation) { relation.schema() } else { &[] };
        check_alias_conflict(left, schema, relation.visible_name(), context)?;
    }
    Ok(())
}

pub(crate) fn check_table_alias(
    scope: &crate::RangeTable<'_>,
    schema: &[u8],
    name: &[u8],
    context: BindingContext<'_>,
) -> error::Result<()> {
    if scope.joined_input {
        return Ok(());
    }
    check_alias_conflict(scope, schema, name, context)
}

fn check_alias_conflict(
    scope: &Scope<'_>,
    schema: &[u8],
    name: &[u8],
    context: BindingContext<'_>,
) -> error::Result<()> {
    // An unaliased PostgreSQL subquery contributes columns but no
    // relation name, including across the two sides of a JOIN.
    if context.catalog_types && name.is_empty() {
        return Ok(());
    }
    if scope.iter().any(|other| {
        table_name_matches(name, other.relation.visible_name(), context)
            && (table_name_matches(schema, other.relation.schema(), context)
                || (context.catalog_types && (schema.is_empty() || !crate::is_unaliased_relation(&other.relation))))
    }) {
        return Err(crate::diagnostic::duplicate_table(name));
    }
    Ok(())
}

pub(crate) enum HybridSearchArgument<'sql> {
    Text(&'sql [u8]),
    NumericText(&'sql [u8]),
    UserVariable(&'sql [u8]),
    Null,
    InvalidType,
    Constant,
}

pub(crate) fn bind_hybrid_search_argument(syntax: &Node) -> HybridSearchArgument<'_> {
    use HybridSearchArgument::*;
    if syntax.kind() == NodeKind::UserVariable {
        return UserVariable(syntax.as_text());
    }
    let Some(literal) = syntax.literal() else {
        return Constant;
    };
    match literal.kind {
        LiteralKind::String if literal.charset.is_empty() && !literal.concatenated => Text(literal.text),
        LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Decimal | LiteralKind::Float => {
            NumericText(literal.text)
        }
        LiteralKind::Null => Null,
        LiteralKind::Boolean => InvalidType,
        _ => Constant,
    }
}

fn bind_record_columns(
    table: &GeneratorTable<'_>,
    argument: &mut Expr,
    catalog: &impl CatalogSnapshot,
) -> error::Result<()> {
    use query::FunctionBody;
    use sql_error::{Diagnostic, SqlState};
    let syntax = |message: &'static str, node: &Node| {
        error::Error::from(Diagnostic::error(SqlState::SYNTAX_ERROR, message).at_offset(node.span().start))
    };
    let anonymous = matches!(argument, Expr::Call { sql: Some(f), .. }
        if f.plpgsql && f.result.oid() == Oid::RECORD && matches!(&f.body, FunctionBody::Block { outputs, .. } if outputs.is_empty()));
    let Some((first, _)) = table.column_definitions().next() else {
        if anonymous {
            return Err(syntax(r#"a column definition list is required for functions returning "record""#, table.argument));
        }
        return Ok(());
    };
    if table.ordinality {
        let mut error = Diagnostic::error(SqlState::SYNTAX_ERROR,
            "WITH ORDINALITY cannot be used with a column definition list");
        error.hint = Some("Put the column definition list inside ROWS FROM().".into());
        return Err(error.at_offset(first.span().start).into());
    }
    if !anonymous {
        let message = match argument.sql_type() {
            Some(ty) if ty.oid() == Oid::RECORD => "a column definition list is redundant for a function with OUT parameters",
            Some(ty) if ty.is_composite() => "a column definition list is redundant for a function returning a named composite type",
            _ => r#"a column definition list is only allowed for functions returning "record""#,
        };
        return Err(syntax(message, first));
    }
    let Expr::Call { sql: Some(f), .. } = argument else { return Err(sql_error::unsupported()) };
    let FunctionBody::Block { outputs, .. } = &mut std::sync::Arc::make_mut(f).body else {
        return Err(sql_error::unsupported());
    };
    let mut names = HashSet::new();
    for (i, (column, ty)) in table.column_definitions().enumerate() {
        let name = column.as_text();
        if !names.insert(name) {
            return Err(Diagnostic::error(SqlState::DUPLICATE_COLUMN,
                format!(r#"column name "{}" specified more than once"#, std::str::from_utf8(name)?)).into());
        }
        let oid = if let Some((schema, name)) = parser::expression::declared_type_name(ty) {
            let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
            let oid = builtins.type_oid(schema, name)?.ok_or_else(|| {
                Diagnostic::error(SqlState::UNDEFINED_OBJECT, format!(r#"type "{name}" does not exist"#))
                    .at_offset(ty.span().start)
            })?;
            oid.as_builtin().filter(|ty| !ty.pseudo() && ty.supports_value()).ok_or_else(sql_error::unsupported)?
        } else {
            let field = crate::ddl::bind_column_type(i as i64 + 1, name, ty, true, true)
                .map_err(|_| sql_error::unsupported())?;
            field.sql_type.and_then(|ty| ty.builtin()).ok_or_else(sql_error::unsupported)?
        };
        outputs.push((std::str::from_utf8(name)?.to_owned(), oid));
    }
    Ok(())
}

fn generator_argument<'sql>(
    syntax: &'sql Node,
    context: BindingContext<'_>,
) -> Option<OperandInput<'sql>> {
    if let Some(literal) = syntax.literal() {
        // A runtime parameter may have any type. The GENERATOR operator owns its integer cast.
        return match literal.kind {
            LiteralKind::Integer | LiteralKind::Decimal | LiteralKind::Placeholder => {
                OperandInput::read(syntax, context)
            }
            _ => None,
        };
    }
    let signs = syntax.numeric_signs()?;
    match signs.operand {
        UnaryOperand::Resolve(operand) if operand.literal().is_some_and(|literal| {
            matches!(literal.kind, LiteralKind::Integer | LiteralKind::Decimal)
        }) => OperandInput::read_operand(syntax, context, 0),
        UnaryOperand::MinimumInteger(_) if signs.negations == 0 => {
            OperandInput::read_operand(syntax, context, 0)
        }
        _ => None,
    }
}

fn bind_json_table_source<'sql, C: CatalogSnapshot + ParameterFacts>(
    table: JsonTable<'sql>,
    scope: &crate::RangeTable<'sql>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<(RangeTableEntry<'sql>, Vec<Column>)>> {
    let Some(alias) = table.alias else { return Ok(None) };
    let name = alias.as_text();
    let namespace = Namespace { query: Some(frame), ..Namespace::from_tables(scope) };
    let Some(input) = crate::OperandInput::read(table.document, context) else { return Ok(None) };
    let document = match input.bind(&namespace, context, ColumnScope::From, catalog) {
        Ok(Some(document)) if document.value_width() == 1 => document,
        Ok(_) => return Ok(None),
        Err(error) if LookupError::missing(&error).is_some() => return Ok(None),
        Err(error) => return Err(error),
    };
    check_table_alias(scope, &[], name, context)?;
    let layout = bind_json_table_columns(table.syntax, |left, right| {
        catalog.identifier_names_equal(left, right)
    })
    .ok_or_else(sql_error::unsupported)?;
    let columns = layout
        .iter()
        .filter_map(|column| {
            column.column_type.clone().map(|column_type| Column {
                id: column.output as u64,
                name: column.name.to_vec(),
                visibility: ColumnVisibility::Visible,
                not_null_for_read: false,
                auto_increment: false,
                generated: false,
                width: column.width,
                column_type,
            })
        })
        .collect();
    // SQL type construction and path validation can fail before a projection diagnostic.
    frame.deferred_child_checks.set(true);
    Ok(Some((RangeTableEntry::JsonTable(BoundJsonTable {
        name, document, path: crate::source_range(table.path), columns: layout,
    }), columns)))
}

fn json_table_column_type(
    kind: parser::JsonColumnKind,
    node: &Node,
) -> Option<(ColumnDesc, ColumnWidth)> {
    use ::sql_types::IntegerWidth;
    let (sql_type, precision) = if kind == parser::JsonColumnKind::Ordinality {
        (
            Oid::INT8.sql_type(),
            crate::types::integer_display_precision(IntegerWidth::I32),
        )
    } else {
        let syntax = parser::expression::type_syntax(parser::expression::json_column_type(node));
        let integer = syntax.integer_declaration().ok()??.bind().ok()?;
        let sql_type = syntax.integer_sql_type()?;
        let precision = integer
            .declared_display_width
            .unwrap_or_else(|| crate::types::integer_display_precision(integer.integer_type));
        (sql_type, precision)
    };
    Some((
        ColumnDesc::new(sql_type, true),
        ColumnWidth::declared(precision, precision.into()),
    ))
}

pub(crate) enum OutputNames<'a> {
    Ascii(HashSet<Vec<u8>>),
    Unicode { names: Vec<&'a [u8]>, equal: fn(&[u8], &[u8]) -> bool },
}

impl<'a> OutputNames<'a> {
    pub(crate) fn new(mut names: impl Iterator<Item = &'a [u8]>, context: BindingContext<'_>) -> Self {
        if names.any(|name| !name.is_ascii()) {
            Self::Unicode { names: Vec::new(), equal: context.identifier_names_equal }
        } else {
            Self::Ascii(HashSet::new())
        }
    }

    pub(crate) fn insert(&mut self, name: &'a [u8]) -> bool {
        match self {
            Self::Ascii(names) => names.insert(name.to_ascii_lowercase()),
            Self::Unicode { names, equal } => {
                if names.iter().any(|previous| equal(previous, name)) {
                    return false;
                }
                names.push(name);
                true
            }
        }
    }
}

pub(crate) fn query_output_column(
    output: &TargetEntry<'_>,
    index: usize,
    name: &[u8],
    rollup: bool,
) -> Option<Column> {
    let expression = &output.expression;
    let mut column_type = match &output.sql_type {
        Some(declaration) => ColumnDesc::new(declaration.clone(), expression.nullable()),
        None => expression.projection_column()?,
    };
    column_type.nullable |= rollup;
    Some(Column {
        id: index as u64,
        name: name.to_vec(),
        visibility: ColumnVisibility::Visible,
        not_null_for_read: !column_type.nullable,
        auto_increment: false,
        generated: false,
        width: expression.width(),
        column_type,
    })
}

impl<'sql> JoinInput<'sql> {
    fn bind(
        self,
        id: SourceId,
        scope: &mut Scope<'sql>,
        rows: Option<&mut JoinRows>,
        frame: QueryScope<'_, 'sql>,
        context: BindingContext<'_>,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<Source>> {
        let using_alias = match &self.constraint {
            ConstraintInput::Using(_, alias) => *alias,
            _ => None,
        };
        let kind = self.kind;
        let left = self.left;
        let right = self.right;
        if matches!(self.constraint, ConstraintInput::Natural)
            && scope[self.tables.clone()].iter().any(|source| {
                matches!(source.relation, RangeTableEntry::Derived { lateral: true, .. })
            })
        {
            return Err(sql_error::unsupported());
        }
        let (conditions, keys) = if let Some(rows) = rows {
            let mut left_row = rows.rows[left.0].take().expect("left output");
            let mut right_row = rows.rows[right.0].take().expect("right output");
            if let Some(alias) = using_alias {
                let conflict = scope[self.tables.clone()].iter()
                    .any(|t| crate::table_name_matches(t.relation.visible_name(), alias, context))
                    || left_row.columns.iter().chain(&right_row.columns).any(|c|
                        c.using_aliases.iter().any(|a| crate::table_name_matches(a, alias, context)));
                if conflict { return Err(crate::diagnostic::duplicate_table(alias)); }
            }
            let mut full_keys = Vec::new();
            if kind == JoinKind::Full {
                full_keys.append(&mut left_row.full_keys);
                full_keys.append(&mut right_row.full_keys);
            }
            let Some((conditions, keys)) = self.bind_constraint(
                scope,
                [&left_row, &right_row],
                &full_keys,
                frame,
                context,
                &mut rows.next_coalesced,
                parameters,
            )?
            else {
                return Ok(None);
            };
            if kind == JoinKind::Right || kind == JoinKind::Full {
                left_row.extend_null();
            }
            if kind == JoinKind::Left || kind == JoinKind::Full {
                right_row.extend_null();
            }
            if kind == JoinKind::Full && !keys.is_empty() {
                full_keys.push(FullJoinKeys {
                    tables: self.tables.clone(),
                    names: keys.iter().map(|key| key.name.clone()).collect(),
                });
            }
            let mut star_merges = if kind == JoinKind::Right {
                right_row.star_merges
            } else {
                left_row.star_merges
            };
            let unicode_keys = star_merges.keys().any(|name| !name.is_ascii())
                || keys.iter().any(|key| !key.name.is_ascii());
            for key in &keys {
                if let Some(merged) = &key.coalesced {
                    let name = key.name.to_ascii_lowercase();
                    set_star_merge(&mut star_merges, name, merged.value(), unicode_keys, &|left, right| {
                        parameters.identifier_names_equal(left, right)
                    });
                }
            }
            let mut columns = if kind == JoinKind::Anti {
                left_row.columns
            } else {
                merge_columns(left_row.columns, right_row.columns, kind, &keys,
                    |left, right| parameters.identifier_names_equal(left, right)).ok_or_else(sql_error::unsupported)?
            };
            if let Some(alias) = using_alias {
                for column in columns.iter_mut().take(keys.len()) {
                    column.using_aliases.push(alias.to_vec());
                }
            }
            if context.catalog_types {
                columns.retain(|c| !matches!(&c.value, ColumnRef::Column(v)
                    if v.catalog_id().is_some_and(|id| (id.0 as i64)<0)));
            }
            rows.rows[id.0] = Some(JoinRow {
                columns,
                full_keys,
                star_merges,
                joined: true,
            });
            (conditions, keys)
        } else {
            let ConstraintInput::On(conditions) = self.constraint else {
                unreachable!("USING requires row outputs");
            };
            let Some(conditions) = conditions.bind(
                &Namespace { query: Some(frame), ..Namespace::from_tables(&scope[self.tables.clone()]) },
                context,
                ColumnScope::On,
                parameters,
            )?
            else {
                return Ok(None);
            };
            (conditions, Vec::new())
        };
        if context.catalog_types {
            for t in &mut scope[self.tables.clone()] {
                t.joined = true;
            }
        }
        let nullable = match kind {
            JoinKind::Left => self.right_tables,
            JoinKind::Right => self.left_tables,
            JoinKind::Full => self.tables,
            _ => 0..0,
        };
        for table in &mut scope[nullable] {
            table.null_extended = true;
        }
        let kind = match kind {
            JoinKind::Inner => query::JoinKind::Inner,
            JoinKind::Straight => query::JoinKind::Straight,
            JoinKind::Left => query::JoinKind::Left,
            JoinKind::Right => query::JoinKind::Right,
            JoinKind::Full => query::JoinKind::Full,
            JoinKind::Anti => query::JoinKind::Anti,
        };
        Ok(Some(Source::Join {
            using_alias: using_alias.map(Vec::from),
            kind,
            left,
            right,
            conditions,
            keys,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_constraint(
        &self,
        scope: &Scope<'sql>,
        inputs: [&JoinRow; 2],
        full_keys: &[FullJoinKeys],
        frame: QueryScope<'_, 'sql>,
        context: BindingContext<'_>,
        next_coalesced: &mut usize,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<JoinConstraintBinding>> {
        let [left_row, right_row] = inputs;
        let names: Vec<&[u8]> = match &self.constraint {
            ConstraintInput::On(conditions) => {
                let namespace = Namespace {
                    tables: &scope[self.tables.clone()],
                    hidden_tables: None,
                    write_target: false,
                    lateral_limits: &[],
                    rows: Some([left_row.columns.as_slice(), right_row.columns.as_slice()]),
                    full_keys,
                    output: None,
                    grouping: None,
                    query_aggregates: false,
                    query_windows: false,
                    named_windows: &[],
                    set_output: false,
                    duplicate_key: None,
                    query: Some(frame),
                };
                return conditions
                    .bind(&namespace, context, ColumnScope::On, parameters)
                    .map(|conditions| conditions.map(|conditions| (conditions, Vec::new())));
            }
            ConstraintInput::Using(names, _) => names.iter().map(Node::as_text).collect(),
            ConstraintInput::Natural => natural_names(scope, self.left_tables.clone(), self.right_tables.clone(),
                |left, right| parameters.identifier_names_equal(left, right)),
        };
        let unicode_names = names.iter().any(|name| !name.is_ascii())
            || inputs.iter().any(|row| row.columns.iter().any(|column| !column.name.is_ascii()));
        let mut seen = HashSet::with_capacity(names.len());
        let mut keys: Vec<JoinKey> = Vec::new();
        let mut conditions = Vec::new();
        for name in names {
            let repeated = if unicode_names {
                keys.iter().any(|key| parameters.identifier_names_equal(&key.name, name))
            } else {
                !seen.insert(name.to_ascii_lowercase())
            };
            if repeated {
                continue;
            }
            let right = right_row.using_value(name, parameters)?;
            let left = left_row.using_value(name, parameters)?;
            let mixed = !comparable_columns(&left, &right);
            if mixed && !(parameters.builtins().is_some()
                && left.descriptor().sql_type.is_numeric() && right.descriptor().sql_type.is_numeric())
            {
                return Ok(None);
            }
            // Outer joins must return the preserved input even if only
            // the nullable side has the common SQL type.
            let converted = if let Some(catalog) = parameters.builtins().filter(|_| mixed) {
                let mut args = [Expr::Column(left.clone()), Expr::Column(right.clone())];
                let common = crate::overload::common(catalog, &mut args, "JOIN/USING")?;
                let input = if self.kind == JoinKind::Right { &right } else { &left };
                let cast = input.descriptor().sql_type != common.sql_type
                    && (self.kind != JoinKind::Inner || right.descriptor().sql_type != common.sql_type);
                let width = left.width().widest(right.width(), &common.sql_type);
                (cast || self.kind == JoinKind::Full).then_some((common, width))
            } else {
                None
            };
            let coalesced = if self.kind == JoinKind::Full || converted.is_some() {
                let Some((column_type, width)) =
                    converted.or_else(|| coalesced_column_type(&left, &right, context))
                else {
                    return Ok(None);
                };
                let index = *next_coalesced;
                *next_coalesced += 1;
                Some(CoalescedColumn {
                    index,
                    left: left.clone(),
                    right: right.clone(),
                    column_type,
                    width,
                })
            } else {
                None
            };
            let mut left_expr = Expr::Column(left);
            let mut right_expr = Expr::Column(right);
            let comparison_type = crate::type_rules::comparison_type(&left_expr, &right_expr);
            let operator = if let Some(catalog) = parameters.builtins().filter(|_| mixed) {
                crate::overload::comparison(catalog, Comparison::Eq, &mut left_expr, &mut right_expr)?
            } else {
                crate::comparison::resolve(parameters, Comparison::Eq, &left_expr, &right_expr)?
            };
            conditions.push(Predicate::Compare {
                operator, comparison_type, left: left_expr, right: right_expr,
            });
            keys.push(JoinKey {
                name: name.to_vec(),
                coalesced,
            });
        }
        Ok(Some((conditions, keys)))
    }
}

fn set_star_merge(
    merges: &mut HashMap<Vec<u8>, ColumnRef>,
    name: Vec<u8>,
    value: ColumnRef,
    unicode_keys: bool,
    names_equal: &impl Fn(&[u8], &[u8]) -> bool,
) {
    if unicode_keys {
        if let Some((_, existing)) = merges.iter_mut().find(|(key, _)| names_equal(key, &name)) {
            *existing = value;
            return;
        }
    }
    merges.insert(name, value);
}

type JoinConstraintBinding = (Vec<Predicate>, Vec<JoinKey>);

fn natural_names<'a>(
    scope: &'a Scope<'_>,
    left_tables: Range<usize>,
    right_tables: Range<usize>,
    names_equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Vec<&'a [u8]> {
    let visible_names = |tables: Range<usize>| {
        scope[tables].iter()
            .flat_map(|table| &table.columns)
            .filter(|column| column.visibility != ColumnVisibility::Hidden)
            .map(|column| column.name.as_slice())
    };
    let left = visible_names(left_tables);
    let right = visible_names(right_tables);
    if left.clone().chain(right.clone()).any(|name| !name.is_ascii()) {
        let right: Vec<_> = right.collect();
        left.filter(|left| right.iter().any(|right| names_equal(left, right))).collect()
    } else {
        let right: HashSet<_> = right.map(<[u8]>::to_ascii_lowercase).collect();
        left.filter(|name| right.contains(&name.to_ascii_lowercase())).collect()
    }
}

fn merge_columns(
    mut left: Vec<RowColumn>,
    mut right: Vec<RowColumn>,
    kind: JoinKind,
    keys: &[JoinKey],
    names_equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Option<Vec<RowColumn>> {
    if keys.is_empty() {
        left.append(&mut right);
        return Some(left);
    }
    // The preserved input supplies a right join's key, but never
    // changes the left-to-right order of the remaining output columns.
    let mut common = Vec::with_capacity(keys.len() + left.len() + right.len());
    for key in keys {
        let take = |columns: &mut Vec<RowColumn>| {
            let i = columns.iter().position(|column| names_equal(&key.name, &column.name))?;
            Some(columns.remove(i))
        };
        let mut column = take(&mut left)?;
        let other = take(&mut right)?;
        if let Some(merged) = &key.coalesced {
            column.value = merged.value();
            column.star_value = merged.value();
        } else {
            let lhs = &column.value.descriptor().sql_type;
            let rhs = &other.value.descriptor().sql_type;
            if kind == JoinKind::Right || (kind == JoinKind::Inner && lhs != rhs
                && lhs.is_numeric() && rhs.is_numeric()
                && query::common_result_type(Some(lhs.clone()), Some(rhs.clone())).as_ref() == Some(rhs)) {
                column = other;
            }
        }
        common.push(column);
    }
    common.append(&mut left);
    common.append(&mut right);
    Some(common)
}

fn bind_function_columns(
    argument: &mut query::Expr,
    columns: &[parser::Node],
    catalog: &dyn crate::catalog::Builtins,
) -> error::Result<()> {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::routines::{Implementation, SessionFunction};
    use sql_types::SqlType;
    let typed = columns
        .first()
        .is_some_and(|c| c.function_column_type().is_some());
    let query::Expr::Call {
        function,
        return_type,
        ..
    } = argument
    else {
        return if typed {
            Err(sql_error::unsupported())
        } else {
            Ok(())
        };
    };
    if !matches!(
        function.implementation(),
        Some(Implementation::Session(
            SessionFunction::JsonPopulate { .. }
        ))
    ) {
        return if typed {
            Err(sql_error::unsupported())
        } else {
            Ok(())
        };
    }
    if return_type.base_type().is_composite() {
        if typed {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                "a column definition list is redundant for a function returning a named composite type").into());
        }
        let fields = catalog.composite_fields(return_type.base_type().oid())?;
        *return_type = SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?;
        return Ok(());
    }
    if !typed {
        return Ok(());
    }
    let mut fields = Vec::new();
    for column in columns {
        let (schema, name, modifiers) = column
            .function_column_type()
            .ok_or_else(sql_error::syntax)?;
        let oid = crate::overload::cast_type_oid(catalog, schema, name)?;
        let ty = if oid.is_builtin() {
            let sizes = modifiers
                .iter()
                .map(|m| {
                    std::str::from_utf8(m.as_text())
                        .ok()
                        .and_then(|s| s.parse::<i32>().ok())
                        .ok_or_else(sql_error::syntax)
                })
                .collect::<error::Result<Vec<_>>>()?;
            crate::overload::builtin_declaration(oid, name, &sizes)?
        } else if let Some(domain) = catalog.domain_type(oid)? {
            domain
        } else if let Some(element) = catalog.record_element(oid)? {
            SqlType::record_array(oid, element).ok_or_else(sql_error::unsupported)?
        } else {
            catalog.composite_fields(oid)?;
            SqlType::composite(oid).ok_or_else(sql_error::unsupported)?
        };
        let label = std::str::from_utf8(column.as_text())?.to_owned();
        if fields.iter().any(|(name, _)| name == &label) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_COLUMN,
                format!(r#"column name "{label}" specified more than once"#),
            )
            .into());
        }
        fields.push((label, ty));
    }
    if let Some(actual) = return_type.record_fields().filter(|f| !f.is_empty()) {
        let mismatch = |detail: String| {
            let mut error = Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "function return row and query-specified return row do not match",
            );
            error.detail = Some(detail);
            error
        };
        if actual.len() != fields.len() {
            return Err(mismatch(format!(
                "Returned row contains {} attribute{}, but query expects {}.",
                actual.len(),
                if actual.len() == 1 { "" } else { "s" },
                fields.len()
            ))
            .into());
        }
        for (i, ((_, source), (_, target))) in actual.iter().zip(&fields).enumerate() {
            if source.oid() != target.oid() {
                return Err(mismatch(format!(
                    "Returned type {} at ordinal position {}, but query expects {}.",
                    catalog.type_label(source.oid())?,
                    i + 1,
                    catalog.type_label(target.oid())?
                ))
                .into());
            }
        }
    }
    *return_type = SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?;
    Ok(())
}

fn bind_table_sample<'sql>(
    syntax: &'sql Node, frame: QueryScope<'_, 'sql>, context: BindingContext<'_>,
    catalog: &impl crate::BindingCatalog,
) -> error::Result<query::SampleClause> {
    use sql_types::postgres::{Oid, routines::Coercion};
    let sample = parser::query::sampling_clause(syntax);
    let namespace = Namespace { query: Some(frame), ..Namespace::from_tables(&[]) };
    let bind = |node, ty: Oid| {
        let value = OperandInput::read(node,context).ok_or_else(sql_error::unsupported)?
            .bind(&namespace,context,ColumnScope::From,catalog)?.ok_or_else(sql_error::unsupported)?;
        if value.contains_aggregate() || value.contains_window() || value.contains_set_returning_call() {
            return Err(sql_error::unsupported());
        }
        let catalog = catalog.builtins().ok_or_else(sql_error::unsupported)?;
        crate::overload::coerce(catalog,value,ty.sql_type(),Coercion::Implicit).map(Box::new)
    };
    Ok(query::SampleClause::Table {
        block: sample.method == parser::SampleMethod::Block,
        percent: bind(sample.percent,Oid::FLOAT4)?,
        seed: sample.seed.map(|arg| bind(arg,Oid::FLOAT8)).transpose()?,
    })
}
