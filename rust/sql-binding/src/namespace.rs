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

use std::ops::Range;

use sql_parser::Node;

use crate::grouping::GroupScope;
use crate::{
    column_named, matches_qualifiers, qualified_name, BindError, ColumnScope, Expression, OutputColumn,
    QueryContext, RelationId, Scope, ScopedTable, ValueRef,
};

pub(crate) struct RowColumn {
    pub(crate) name: Vec<u8>,
    pub(crate) value: ValueRef,
    pub(crate) star_value: ValueRef,
    pub(crate) visible: bool,
}

pub(crate) struct FullJoinKeys {
    pub(crate) tables: Range<usize>,
    pub(crate) names: Vec<Vec<u8>>,
}

impl FullJoinKeys {
    fn contains(&self, relation: RelationId, name: &[u8]) -> bool {
        self.tables.contains(&relation.0)
            && self.names.iter().any(|key| key.eq_ignore_ascii_case(name))
    }
}

pub(crate) struct Namespace<'scope, 'sql> {
    pub(crate) tables: &'scope Scope<'sql>,
    pub(crate) rows: Option<[&'scope [RowColumn]; 2]>,
    pub(crate) full_keys: &'scope [FullJoinKeys],
    pub(crate) output: Option<&'scope [OutputColumn<'sql>]>,
    pub(crate) grouping: Option<GroupScope<'scope>>,
    pub(crate) query_aggregates: bool,
}

impl<'scope, 'sql> Namespace<'scope, 'sql> {
    pub(crate) fn from_tables(tables: &'scope Scope<'sql>) -> Self {
        Self {
            tables,
            rows: None,
            full_keys: &[],
            output: None,
            grouping: None,
            query_aggregates: false,
        }
    }

    pub(crate) fn target<'a>(&'a self, expression: &'a Expression) -> &'a Expression {
        if let Expression::OutputColumn { index, .. } = expression {
            &self.output.expect("bound output namespace")[*index].expression
        } else {
            expression
        }
    }

    pub(crate) fn check_qualifier<E>(
        &self,
        table: &ScopedTable<'_>,
        name: &[u8],
    ) -> Result<(), BindError<E>> {
        if self
            .full_keys
            .iter()
            .any(|keys| keys.contains(table.id, name))
        {
            Err(BindError::QualifiedUsingColumn)
        } else {
            Ok(())
        }
    }
}

pub(crate) fn bind_column<E>(
    path: &[Node],
    scope: &Namespace<'_, '_>,
    context: QueryContext<'_>,
    location: ColumnScope,
) -> Result<ValueRef, BindError<E>> {
    let [qualifier @ .., name] = path else {
        unreachable!("nonempty column path")
    };
    let name = name.as_text();
    let diagnostic = || {
        qualified_name(
            path,
            if context.lowercase_table_names {
                qualifier.len()
            } else {
                0
            },
        )
    };
    if qualifier.is_empty() {
        if let Some(rows) = scope.rows {
            return unique(
                rows.into_iter()
                    .flatten()
                    .filter(|column| column.name.eq_ignore_ascii_case(name))
                    .map(|column| column.value),
                diagnostic,
                location,
            );
        }
    }
    let (table, value) = unique(
        scope.tables.iter().filter_map(|table| {
            if !matches_qualifiers(qualifier, &table.relation, context) {
                return None;
            }
            column_named(&table.columns, name).map(|column| (table, table.column_ref(column)))
        }),
        diagnostic,
        location,
    )?;
    if !qualifier.is_empty() {
        scope.check_qualifier(table, name)?;
    }
    Ok(ValueRef::Column(value))
}

pub(crate) fn unique<T, E>(
    mut matches: impl Iterator<Item = T>,
    name: impl Fn() -> Vec<u8>,
    location: ColumnScope,
) -> Result<T, BindError<E>> {
    let first = matches
        .next()
        .ok_or_else(|| BindError::UnknownColumn(name(), location))?;
    if matches.next().is_some() {
        return Err(BindError::AmbiguousColumn(name(), location));
    }
    Ok(first)
}
