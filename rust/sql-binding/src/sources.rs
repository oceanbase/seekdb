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

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ops::Range,
};

use sql_parser::{
    query::{DerivedTable, JoinConstraint, NamedTable},
    JoinKind, Node,
};

use crate::namespace::{unique, FullJoinKeys, Namespace, RowColumn};
use crate::predicate::{comparable_columns, Comparison, Conditions, Predicate};
use crate::types::ScalarType;
use crate::{
    append_relation, bind_query_block, ordinary_identifier, read_relations, table_name_matches,
    BindError, BoundRelation, CatalogSnapshot, Column, ColumnScope, ColumnType, Expression,
    ParameterFacts, QueryContext, RelationId, Scope, ScopedTable, ValueRef,
};

#[derive(Clone, Copy)]
pub struct SourceId(pub usize);

pub struct Sources {
    pub nodes: Vec<(SourceId, Source)>,
    pub roots: Vec<SourceId>,
}

pub enum Source {
    Table(RelationId),
    Join {
        kind: JoinKind,
        left: SourceId,
        right: SourceId,
        conditions: Vec<Predicate>,
        keys: Vec<JoinKey>,
    },
}

pub struct JoinKey {
    pub name: Vec<u8>,
    pub coalesced: Option<CoalescedColumn>,
}

pub struct CoalescedColumn {
    pub index: usize,
    pub left: ValueRef,
    pub right: ValueRef,
}

impl CoalescedColumn {
    fn value(&self) -> ValueRef {
        let mut ty = self.left.ty();
        let right = self.right.ty();
        ty.precision = ty.precision.max(right.precision);
        ty.length = ty.length.max(right.length);
        ty.nullable |= right.nullable;
        ValueRef::Coalesced {
            index: self.index,
            ty,
        }
    }
}

pub(crate) struct SourceInput<'sql> {
    names: Vec<NamedTable<'sql>>,
    leaves: usize,
    nodes: Vec<(SourceId, SourceInputNode<'sql>)>,
    roots: Vec<SourceId>,
    needs_rows: bool,
}

pub(crate) struct BoundFrom<'sql> {
    pub(crate) scope: Vec<ScopedTable<'sql>>,
    pub(crate) sources: Sources,
    pub(crate) row: Option<JoinRow>,
}

enum SourceInputNode<'sql> {
    Table,
    Derived(DerivedTable<'sql>),
    Join(JoinInput<'sql>),
}

struct JoinInput<'sql> {
    kind: JoinKind,
    left: SourceId,
    right: SourceId,
    tables: Range<usize>,
    right_start: usize,
    constraint: ConstraintInput<'sql>,
}

enum ConstraintInput<'sql> {
    On(Conditions<'sql>),
    Using(&'sql [Node]),
    Natural,
}

enum Visit<'sql> {
    Enter(&'sql Node),
    FinishJoin(SourceId, JoinKind, ConstraintInput<'sql>),
}

struct Subtree {
    id: SourceId,
    first_table: usize,
}

#[derive(Default)]
pub(crate) struct JoinRow {
    pub(crate) columns: Vec<RowColumn>,
    pub(crate) full_keys: Vec<FullJoinKeys>,
    star_merges: HashMap<Vec<u8>, ValueRef>,
    joined: bool,
}

impl JoinRow {
    fn from_table(table: &ScopedTable<'_>) -> Self {
        Self {
            columns: table
                .columns
                .iter()
                .map(|column| RowColumn {
                    name: column.name.clone(),
                    value: ValueRef::Column(table.column_ref(column)),
                    star_value: ValueRef::Column(table.column_ref(column)),
                    visible: column.star_visible,
                })
                .collect(),
            ..Self::default()
        }
    }

    fn using_value<E>(&self, name: &[u8]) -> Result<ValueRef, BindError<E>> {
        unique(
            self.columns
                .iter()
                .filter(|column| column.name.eq_ignore_ascii_case(name))
                .map(|column| column.value),
            || name.to_vec(),
            ColumnScope::From,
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
    fn finish(mut self, roots: &[SourceId]) -> JoinRow {
        let mut root_rows = Vec::with_capacity(roots.len());
        let mut overrides = HashMap::new();
        for root in roots {
            let mut row = self.rows[root.0].take().expect("root output");
            overrides.extend(row.star_merges.drain());
            root_rows.push(row);
        }
        let mut combined = JoinRow::default();
        for mut row in root_rows {
            if row.joined && !overrides.is_empty() {
                // Bare stars of joined roots reuse coalesced keys from the joined roots in FROM order.
                for column in &mut row.columns {
                    if let Some(value) = overrides.get(&column.name.to_ascii_lowercase()) {
                        column.star_value = *value;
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
    pub(crate) fn read(roots: &'sql [Node], context: QueryContext<'_>) -> Option<Self> {
        let mut input = Self {
            names: Vec::new(),
            leaves: 0,
            nodes: Vec::new(),
            roots: Vec::with_capacity(roots.len()),
            needs_rows: false,
        };
        let mut next_id = 0;
        let mut pending = Vec::new();
        let mut completed = Vec::new();
        for root in roots {
            pending.push(Visit::Enter(root));
            while let Some(visit) = pending.pop() {
                match visit {
                    Visit::Enter(node) => {
                        let id = SourceId(next_id);
                        next_id += 1;
                        if let Some(table) = node.as_named_table() {
                            completed.push(Subtree {
                                id,
                                first_table: input.leaves,
                            });
                            input.leaves += 1;
                            input.names.push(table);
                            input.nodes.push((id, SourceInputNode::Table));
                        } else if let Some(table) = node.as_derived_table() {
                            completed.push(Subtree {
                                id,
                                first_table: input.leaves,
                            });
                            input.leaves += 1;
                            input.nodes.push((id, SourceInputNode::Derived(table)));
                        } else {
                            let join = node.as_joined_table()?;
                            let constraint = match join.constraint {
                                JoinConstraint::None => ConstraintInput::On(Conditions::default()),
                                JoinConstraint::On(node) => {
                                    ConstraintInput::On(Conditions::read(Some(node), context)?)
                                }
                                JoinConstraint::Using(names) => {
                                    if !names.iter().all(|name| ordinary_identifier(name.as_text()))
                                    {
                                        return None;
                                    }
                                    input.needs_rows = true;
                                    ConstraintInput::Using(names)
                                }
                                JoinConstraint::Natural => {
                                    input.needs_rows = true;
                                    ConstraintInput::Natural
                                }
                            };
                            pending.push(Visit::FinishJoin(id, join.kind, constraint));
                            pending.push(Visit::Enter(join.right));
                            pending.push(Visit::Enter(join.left));
                        }
                    }
                    Visit::FinishJoin(id, kind, constraint) => {
                        let right = completed.pop().expect("right join input");
                        let left = completed.pop().expect("left join input");
                        input.nodes.push((
                            id,
                            SourceInputNode::Join(JoinInput {
                                kind,
                                left: left.id,
                                right: right.id,
                                tables: left.first_table..input.leaves,
                                right_start: right.first_table,
                                constraint,
                            }),
                        ));
                        completed.push(Subtree {
                            id,
                            first_table: left.first_table,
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
        original_sql: &'sql [u8],
        context: QueryContext<'_>,
        catalog: &mut C,
        depth: usize,
        deferred_child_checks: &Cell<bool>,
    ) -> Result<Option<BoundFrom<'sql>>, BindError<C::Error>> {
        let count = self.leaves;
        let Some(mut lookups) = read_relations(self.names, context, catalog) else {
            return Ok(None);
        };
        let mut scope = Vec::with_capacity(count);
        let mut nodes = Vec::with_capacity(self.nodes.len());
        let mut rows = self.needs_rows.then(|| JoinRows {
            rows: (0..self.nodes.len()).map(|_| None).collect(),
            next_coalesced: 0,
        });
        for (id, node) in self.nodes {
            let source = match node {
                SourceInputNode::Table => {
                    let (source, lookup) = lookups.next().expect("catalog lookup for FROM table");
                    let Some(relation) = append_relation(&mut scope, source, lookup, context)?
                    else {
                        return Ok(None);
                    };
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(JoinRow::from_table(&scope[relation.0]));
                    }
                    Source::Table(relation)
                }
                SourceInputNode::Derived(table) => {
                    let Some(relation) = bind_derived_table(
                        table, &mut scope, original_sql, context, catalog, depth + 1,
                        deferred_child_checks,
                    )? else {
                        return Ok(None);
                    };
                    if let Some(rows) = &mut rows {
                        rows.rows[id.0] = Some(JoinRow::from_table(&scope[relation.0]));
                    }
                    Source::Table(relation)
                }
                SourceInputNode::Join(join) => {
                    let Some(source) =
                        join.bind(id, &mut scope, rows.as_mut(), context, catalog)?
                    else {
                        return Ok(None);
                    };
                    source
                }
            };
            nodes.push((id, source));
        }
        let row = rows.map(|rows| rows.finish(&self.roots));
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

fn bind_derived_table<'sql, C: CatalogSnapshot + ParameterFacts>(
    table: DerivedTable<'sql>,
    scope: &mut Vec<ScopedTable<'sql>>,
    original_sql: &'sql [u8],
    context: QueryContext<'_>,
    catalog: &mut C,
    depth: usize,
    deferred_child_checks: &Cell<bool>,
) -> Result<Option<RelationId>, BindError<C::Error>> {
    let alias = table.alias.map(Node::as_text);
    if alias.is_some_and(|name| !ordinary_identifier(name)) {
        return Ok(None);
    }
    let Some(query) = bind_query_block(table.query, original_sql, context, catalog, depth, deferred_child_checks)? else {
        return Ok(None);
    };
    if !deferred_child_checks.get() {
        let output = Namespace {
            output: Some(&query.projection),
            ..Namespace::from_tables(&[])
        };
        deferred_child_checks.set(
            query.grouping.is_some()
                || !query.having.is_empty()
                || query.projection.iter().any(|column| column.expression.has_aggregate(&output))
                || query.order.iter().any(|key| key.expression.has_aggregate(&output)),
        );
    }
    if !table.columns.is_empty() && table.columns.len() != query.projection.len() {
        return Err(BindError::DerivedColumnCount);
    }
    let rollup = query.grouping.as_ref().is_some_and(|grouping| grouping.rollup);
    let aliases: Vec<_> = table.columns.iter().map(Node::as_text).collect();
    let mut names = HashSet::with_capacity(query.projection.len());
    let mut columns = Vec::with_capacity(query.projection.len());
    for (index, output) in query.projection.iter().enumerate() {
        let name = aliases.get(index).copied().unwrap_or(&output.display_name);
        if !name.is_ascii() {
            return Ok(None);
        }
        if !names.insert(name.to_ascii_lowercase()) {
            return Err(BindError::DuplicateDerivedColumn(name.to_vec()));
        }
        let mut ty = output.expression.scalar_type().unwrap_or(ColumnType {
            scalar: ScalarType::Untyped,
            nullable: true,
            precision: -1,
            scale: -1,
            length: -1,
            collation: 63,
            length_in_characters: false,
        });
        ty.nullable |= rollup;
        columns.push(Column {
            id: index as u64,
            name: name.to_vec(),
            star_visible: true,
            generated: false,
            ty,
        });
    }
    if let Some(alias) = alias {
        if scope.iter().any(|other| {
            other.relation.database().is_empty()
                && table_name_matches(alias, other.relation.visible_name(), context)
        }) {
            return Err(BindError::DuplicateTable(alias.to_vec()));
        }
    }
    let id = RelationId(scope.len());
    scope.push(ScopedTable {
        id,
        relation: BoundRelation::Derived {
            query: Box::new(query),
            alias,
            column_aliases: aliases,
        },
        columns,
        has_triggers: false,
        null_extended: false,
    });
    Ok(Some(id))
}

impl JoinInput<'_> {
    fn bind<E>(
        self,
        id: SourceId,
        scope: &mut Scope<'_>,
        rows: Option<&mut JoinRows>,
        context: QueryContext<'_>,
        parameters: &impl ParameterFacts,
    ) -> Result<Option<Source>, BindError<E>> {
        let kind = self.kind;
        let left = self.left;
        let right = self.right;
        let (conditions, keys) = if let Some(rows) = rows {
            let mut left_row = rows.rows[left.0].take().expect("left output");
            let mut right_row = rows.rows[right.0].take().expect("right output");
            let mut full_keys = Vec::new();
            if kind == JoinKind::Full {
                full_keys.append(&mut left_row.full_keys);
                full_keys.append(&mut right_row.full_keys);
            }
            let Some((conditions, keys)) = self.bind_constraint(
                scope,
                [&left_row, &right_row],
                &full_keys,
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
            for key in &keys {
                if let Some(merged) = &key.coalesced {
                    star_merges.insert(key.name.to_ascii_lowercase(), merged.value());
                }
            }
            let columns = merge_columns(left_row.columns, right_row.columns, kind, &keys);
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
                &Namespace::from_tables(&scope[self.tables.clone()]),
                context,
                ColumnScope::On,
                parameters,
            )?
            else {
                return Ok(None);
            };
            (conditions, Vec::new())
        };
        let nullable = match kind {
            JoinKind::Left => self.right_start..self.tables.end,
            JoinKind::Right => self.tables.start..self.right_start,
            JoinKind::Full => self.tables,
            _ => 0..0,
        };
        for table in &mut scope[nullable] {
            table.null_extended = true;
        }
        Ok(Some(Source::Join {
            kind,
            left,
            right,
            conditions,
            keys,
        }))
    }

    fn bind_constraint<E>(
        &self,
        scope: &Scope<'_>,
        inputs: [&JoinRow; 2],
        full_keys: &[FullJoinKeys],
        context: QueryContext<'_>,
        next_coalesced: &mut usize,
        parameters: &impl ParameterFacts,
    ) -> Result<Option<JoinConstraintBinding>, BindError<E>> {
        let [left_row, right_row] = inputs;
        let names: Vec<&[u8]> = match &self.constraint {
            ConstraintInput::On(conditions) => {
                let namespace = Namespace {
                    tables: &scope[self.tables.clone()],
                    rows: Some([left_row.columns.as_slice(), right_row.columns.as_slice()]),
                    full_keys,
                    output: None,
                    grouping: None,
                    query_aggregates: false,
                };
                return conditions
                    .bind(&namespace, context, ColumnScope::On, parameters)
                    .map(|conditions| conditions.map(|conditions| (conditions, Vec::new())));
            }
            ConstraintInput::Using(names) => names.iter().map(Node::as_text).collect(),
            ConstraintInput::Natural => natural_names(scope, self.tables.clone(), self.right_start),
        };
        let mut seen = HashSet::with_capacity(names.len());
        let mut keys = Vec::new();
        let mut conditions = Vec::new();
        for name in names {
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let right = right_row.using_value(name)?;
            let left = left_row.using_value(name)?;
            if !comparable_columns(left, right) {
                return Ok(None);
            }
            conditions.push(Predicate::Compare {
                operator: Comparison::Equal,
                left: Expression::Column(left),
                right: Expression::Column(right),
            });
            let coalesced = (self.kind == JoinKind::Full).then(|| {
                let index = *next_coalesced;
                *next_coalesced += 1;
                CoalescedColumn { index, left, right }
            });
            keys.push(JoinKey {
                name: name.to_vec(),
                coalesced,
            });
        }
        Ok(Some((conditions, keys)))
    }
}

type JoinConstraintBinding = (Vec<Predicate>, Vec<JoinKey>);

fn natural_names<'a>(
    scope: &'a Scope<'_>,
    tables: Range<usize>,
    right_start: usize,
) -> Vec<&'a [u8]> {
    let right: HashSet<_> = scope[right_start..tables.end]
        .iter()
        .flat_map(|table| &table.columns)
        .map(|column| column.name.to_ascii_lowercase())
        .collect();
    scope[tables.start..right_start]
        .iter()
        .flat_map(|table| &table.columns)
        .map(|column| column.name.as_slice())
        .filter(|name| right.contains(&name.to_ascii_lowercase()))
        .collect()
}

fn merge_columns(
    mut left: Vec<RowColumn>,
    mut right: Vec<RowColumn>,
    kind: JoinKind,
    keys: &[JoinKey],
) -> Vec<RowColumn> {
    if keys.is_empty() {
        left.append(&mut right);
        return left;
    }
    if kind == JoinKind::Right {
        std::mem::swap(&mut left, &mut right);
    }
    let mut common = Vec::with_capacity(keys.len());
    let mut rest = Vec::new();
    for mut column in left {
        let key = keys
            .iter()
            .find(|key| key.name.eq_ignore_ascii_case(&column.name));
        match key {
            Some(key) => {
                if let Some(merged) = &key.coalesced {
                    column.value = merged.value();
                }
                common.push(column);
            }
            None => rest.push(column),
        }
    }
    common.append(&mut rest);
    common.extend(right.into_iter().filter(|column| {
        !keys
            .iter()
            .any(|key| key.name.eq_ignore_ascii_case(&column.name))
    }));
    common
}
