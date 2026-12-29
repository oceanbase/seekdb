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

//! Logical scope for expressions that refer to a sibling input or an
//! enclosing row. Edges in the join graph use stable range indices.
//! Apply, WITH and set operands keep their own projection and namespace.
//! Expanding a scope consumes the graph, including the original scan bindings.

use super::{ScanBinding, SourceIdentity};
use query::{
    ColumnRef, Expr, Grouping, Limit, Predicate, QueryLock, RelationIndex, RelationRef, SortKey,
    Sources, TargetEntry,
};
use sql_types::query::SetOperator;
use std::borrow::Cow;

pub struct Scope<'sql> {
    pub(crate) input: JoinGraph<'sql>,
    pub(crate) predicates: Vec<Predicate>,
    pub(crate) group: Option<Grouping>,
    pub(crate) having: Vec<Predicate>,
    pub(crate) output: Projection<'sql>,
    pub(crate) order: Vec<SortKey>,
    pub(crate) limit: Option<Limit>,
    pub(crate) apply: Vec<Scope<'sql>>,
    pub(crate) definitions: Vec<Definition<'sql>>,
}

pub(crate) struct JoinGraph<'sql> {
    pub operands: Vec<Operand<'sql>>,
    pub joins: Sources<Predicate>,
    pub set: Option<Box<Set<'sql>>>,
    pub lock: Option<QueryLock>,
    pub lock_targets: Vec<RelationIndex>,
    pub hinted: bool,
    pub collapse_limit: Option<usize>,
    pub straight: bool,
}

pub(crate) struct Projection<'sql> {
    pub columns: Vec<TargetEntry<'sql>>,
    pub window_columns: Vec<ColumnRef>,
    pub distinct: bool,
    pub distinct_on: usize,
    pub requested_order: usize,
    pub row_presence: bool,
    pub values_list: bool,
    pub calc_found_rows: bool,
    pub has_warnings: bool,
}

pub(crate) struct Definition<'sql> {
    pub name: Cow<'sql, [u8]>,
    pub column_aliases: Vec<Cow<'sql, [u8]>>,
    pub materialized: bool,
    pub plan: Scope<'sql>,
}

pub(crate) enum Operand<'sql> {
    Scan(ScanBinding<'sql>),
    View {
        table: RelationRef<'sql>,
        query: Box<Scope<'sql>>,
        referenced: Vec<u64>,
    },
    Derived {
        query: Box<Scope<'sql>>,
        joined: bool,
        alias: Cow<'sql, [u8]>,
        column_aliases: Vec<Cow<'sql, [u8]>>,
        snapshot: Option<Box<Expr>>,
        hybrid_search: bool,
        lateral: bool,
    },
    CommonTable {
        reference: query::CommonTableRef,
        name: Cow<'sql, [u8]>,
        alias: Option<Cow<'sql, [u8]>>,
    },
    WorkingTable {
        name: Vec<u8>,
        alias: Option<Cow<'sql, [u8]>>,
    },
    Function {
        columns: Vec<Vec<u8>>,
        cast: bool,
        argument: Expr,
        function_source: bool,
        ordinality: bool,
        alias: Cow<'sql, [u8]>,
    },
    Values {
        single: bool,
        cells: Vec<Expr>,
    },
    JsonTable {
        document: Expr,
    },
}

pub(crate) struct Set<'sql> {
    pub operator: SetOperator,
    pub input: SetInput<'sql>,
}

pub(crate) enum SetInput<'sql> {
    Compound(Vec<Scope<'sql>>),
    Recursive(Box<[Scope<'sql>; 2]>, Option<Box<query::TraversalSpec>>),
    Values { rows: Vec<Expr> },
}

impl<'sql> Scope<'sql> {
    pub(super) fn build(query: query::BoundQuery<'sql>, sources: &mut Vec<SourceIdentity>) -> Self {
        // Bind view output references before consuming the input namespace.
        // Invalidated, unreferenced columns can be masked by a later rule.
        let mut selected = Vec::new();
        if query
            .relations
            .iter()
            .any(|r| matches!(r, query::RangeTableEntry::View { .. }))
        {
            query.visit_selected_columns(|_, oid, id| {
                if let Some(id) = id {
                    selected.push((oid, id));
                }
                false
            });
        }
        let operands = query
            .relations
            .into_iter()
            .map(|entry| {
                use query::RangeTableEntry as Entry;
                match entry {
                    Entry::Table(relation) => {
                        let instance = sources.len();
                        sources.push(SourceIdentity { table: relation.id, version: relation.version });
                        Operand::Scan(ScanBinding { instance, relation })
                    }
                    Entry::View { table, query } => Operand::View {
                        referenced: selected
                            .iter()
                            .filter_map(|&(oid, id)| (oid == table.id).then_some(id))
                            .collect(),
                        table,
                        query: Box::new(Self::build(*query, sources)),
                    },
                    Entry::Derived {
                        query,
                        joined,
                        alias,
                        column_aliases,
                        snapshot,
                        hybrid_search,
                        lateral,
                        ..
                    } => Operand::Derived {
                        query: Box::new(Self::build(*query, sources)),
                        joined,
                        alias,
                        column_aliases,
                        snapshot,
                        hybrid_search,
                        lateral,
                    },
                    Entry::Values { cells, column_types, generated } => Operand::Values {
                        single: generated.is_none() && cells.len() == column_types.len(), cells,
                    },
                    Entry::CommonTable {
                        reference,
                        name,
                        alias,
                    } => Operand::CommonTable {
                        reference,
                        name,
                        alias,
                    },
                    Entry::WorkingTable { name, alias, .. } => {
                        Operand::WorkingTable { name, alias }
                    }
                    Entry::Generator {
                        columns,
                        cast,
                        argument,
                        function_source,
                        ordinality,
                        alias,
                        ..
                    } => Operand::Function {
                        columns,
                        cast,
                        argument,
                        function_source,
                        ordinality,
                        alias,
                    },
                    Entry::JsonTable(table) => Operand::JsonTable {
                        document: table.document,
                    },
                }
            })
            .collect();
        let set = query.set.map(|set| {
            Box::new(Set {
                operator: set.operator,
                input: match set.input {
                    query::SetInput::Values { rows, .. } => SetInput::Values { rows },
                    query::SetInput::Compound(branches) => SetInput::Compound(
                        branches
                            .into_iter()
                            .map(|arm| Self::build(arm.query, sources))
                            .collect(),
                    ),
                    query::SetInput::Recursive(terms, traversal) => {
                        SetInput::Recursive(Box::new(terms.map(|child| Self::build(child, sources))), traversal)
                    }
                },
            })
        });
        Self {
            input: JoinGraph {
                operands,
                joins: query.sources,
                set,
                lock: query.lock,
                lock_targets: query.lock_targets,
                hinted: !query.hints.items.is_empty(),
                straight: query.options.straight_join,
                collapse_limit: None,
            },
            predicates: query.filter,
            group: query.grouping,
            having: query.having,
            output: Projection {
                columns: query.projection,
                window_columns: query.named_window_columns,
                distinct: query.options.distinct,
                distinct_on: query.options.distinct_on,
                requested_order: query.options.requested_order,
                values_list: query.options.values_list,
                row_presence: query.options.row_presence,
                calc_found_rows: query.options.calc_found_rows,
                has_warnings: !query.warnings.is_empty(),
            },
            order: query.order,
            limit: query.limit,
            apply: query.subqueries.into_iter().map(|child| Self::build(child, sources)).collect(),
            definitions: query
                .common_tables
                .into_iter()
                .map(|definition| Definition {
                    materialized: definition.materialized,
                    name: definition.name,
                    column_aliases: definition.column_aliases,
                    plan: Self::build(definition.query, sources),
                })
                .collect(),
        }
    }

    pub(crate) fn nested(&mut self) -> impl Iterator<Item = &mut Self> {
        let terms: &mut [Self] = match self.input.set.as_mut().map(|set| &mut set.input) {
            Some(SetInput::Compound(arms)) => arms,
            Some(SetInput::Recursive(terms, _)) => terms.as_mut_slice(),
            _ => &mut [],
        };
        self.apply
            .iter_mut()
            .chain(self.definitions.iter_mut().map(|def| &mut def.plan))
            .chain(terms)
    }

    pub(crate) fn locks_rows(&self) -> bool {
        let terms: &[Self] = match self.input.set.as_ref().map(|set| &set.input) {
            Some(SetInput::Compound(arms)) => arms,
            Some(SetInput::Recursive(terms, _)) => terms.as_slice(),
            _ => &[],
        };
        self.input.lock.is_some()
            || self.input.operands.iter().any(|operand| match operand {
                Operand::Derived { query, .. } | Operand::View { query, .. } => query.locks_rows(),
                _ => false,
            })
            || self
                .apply
                .iter()
                .chain(self.definitions.iter().map(|def| &def.plan))
                .chain(terms)
                .any(Self::locks_rows)
    }

    pub(crate) fn has_aggregates(&self) -> bool {
        self.output
            .columns
            .iter()
            .any(|item| item.expression.contains_aggregate())
            || self
                .order
                .iter()
                .any(|key| key.expression.contains_aggregate())
    }
}
