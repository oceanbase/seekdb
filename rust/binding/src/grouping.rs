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
use std::cell::RefCell;

use parser::{
    query::{Grouping as ParsedGrouping, NullPlacement, SortDirection, SortKey as ParsedSortKey},
    LiteralKind, Node,
};

use crate::namespace::bind_catalog_column;
use crate::scalar::{OperandInput, MAX_EXPRESSION_DEPTH};
use crate::tail::{catalog_output_column, OutputReference};
use crate::{
    matches_qualifiers, qualified_name, SortKey, ColumnScope, Expr, Namespace,
    TargetEntry, BindingContext, ColumnRef,
};

pub use query::{BindingWarning, Grouping};

#[derive(Clone, Copy)]
pub(crate) struct GroupScope<'a> {
    pub(crate) warnings: &'a RefCell<Vec<BindingWarning>>,
    pub(crate) keys: &'a [SortKey],
}

pub(crate) struct GroupingInput<'sql> {
    keys: Vec<(ParsedSortKey<'sql>, GroupKey<'sql>)>,
    rollup: bool,
    set_sizes: Option<Vec<usize>>,
}

enum GroupKey<'sql> {
    Position(i64),
    Expression(OperandInput<'sql>),
    NestedRow,
}

impl<'sql> GroupingInput<'sql> {
    pub(crate) fn read(grouping: ParsedGrouping<'sql>, context: BindingContext<'_>) -> Option<Self> {
        let mut keys = Vec::new();
        let set_sizes = grouping.set_sizes();
        for sort in grouping.keys() {
            let mut pending = vec![(sort.expression, 0)];
            while let Some((node, depth)) = pending.pop() {
                let key = if let Some(row) = node.row_expression() {
                    if set_sizes.is_some() { return None; }
                    if depth >= MAX_EXPRESSION_DEPTH {
                        return None;
                    }
                    if depth == 0 || row.len() <= 1 {
                        pending.extend(row.iter().rev().map(|node| (node, depth + 1)));
                        continue;
                    }
                    GroupKey::NestedRow
                } else if let Some(literal) = node
                    .literal()
                    .filter(|value| value.kind == LiteralKind::Integer)
                {
                    GroupKey::Position(literal.integer as i64)
                } else {
                    GroupKey::Expression(OperandInput::read(node, context)?)
                };
                keys.push((ParsedSortKey { ..sort }, key));
            }
        }
        Some(Self {
            keys,
            rollup: grouping.rollup(),
            set_sizes,
        })
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<Grouping>> {
        let mut keys = Vec::with_capacity(self.keys.len());
        let mut explicit_direction = false;
        let projection = scope.output.unwrap_or_default();
        for (sort, key) in &self.keys {
            let expression = match key {
                GroupKey::Position(position) => {
                    let index = usize::try_from(*position).unwrap_or(0).wrapping_sub(1);
                    let Some(column) = projection.get(index) else {
                        if context.catalog_types {
                            return Err(crate::diagnostic::sort_position("GROUP BY", *position, sort.expression.span().start));
                        }
                        return Err(LookupError::UnknownColumn(
                            position.to_string().into_bytes(),
                            ColumnScope::Group,
                            None,
                        ).into());
                    };
                    if column.expression.has_aggregate(scope) || column.expression.has_window(scope) {
                        return Err(crate::diagnostic::grouping());
                    }
                    output(index, column)
                }
                GroupKey::Expression(input) => {
                    let Some(expression) =
                        input.bind(scope, context, ColumnScope::Group, parameters)?
                    else {
                        return Ok(None);
                    };
                    expression
                }
                GroupKey::NestedRow => return Err(crate::diagnostic::grouping()),
            };
            if expression.has_window(scope) {
                return Err(crate::diagnostic::window("invalid use of a window function"));
            }
            let descending = sort.direction == SortDirection::Descending;
            explicit_direction |= sort.direction != SortDirection::Unspecified;
            keys.push(SortKey {
                expression,
                descending,
                nulls_first: sort.direction == SortDirection::Unspecified
                    || sort.nulls == NullPlacement::First
                    || (sort.nulls == NullPlacement::Default && !descending),
            });
        }
        let mut sets = Vec::new();
        if let Some(sizes) = &self.set_sizes {
            let mut inputs = std::mem::take(&mut keys).into_iter();
            for &size in sizes {
                let mut members = Vec::with_capacity(size);
                for key in inputs.by_ref().take(size) {
                    let index = keys.iter().position(|k| k.expression == key.expression)
                        .unwrap_or_else(|| { keys.push(key); keys.len() - 1 });
                    if !members.contains(&index) { members.push(index); }
                }
                sets.push(members);
            }
        }
        Ok(Some(Grouping {
            sets,
            keys,
            explicit_direction,
            rollup: self.rollup,
        }))
    }
}

pub(crate) fn check_grouping_arguments(
    projection: &[TargetEntry<'_>],
    grouping: Option<&Grouping>,
    having: &[query::Predicate],
    order: &[SortKey],
) -> error::Result<()> {
    let matches_key = |expr: &Expr| grouping.is_some_and(|group| group.keys.iter().any(|key| {
        match &key.expression {
            Expr::OutputRef { index, .. } => projection.get(index.0).is_some_and(|entry| entry.expression == *expr),
            key => key == expr,
        }
    }));
    let invalid = |expr: &Expr| {
        let mut invalid = false;
        expr.visit_group_inputs(&[], &mut |node| {
            if let Expr::Aggregate(agg) = node {
                invalid |= agg.function.is_none()
                    && !agg.arguments.iter().all(matches_key);
            }
        });
        invalid
    };
    if projection.iter().any(|entry| invalid(&entry.expression))
        || having.iter().any(|test| test.any_child(invalid))
        || order.iter().any(|key| invalid(&key.expression))
    {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::GROUPING_ERROR,
            "arguments to GROUPING must be grouping expressions of the associated query level").into());
    }
    Ok(())
}

fn output(index: usize, column: &TargetEntry<'_>) -> Expr {
    column.reference(crate::OutputOrdinal(index))
}

pub(crate) fn bind_column_reference(
    path: &[Node],
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
    location: ColumnScope,
    catalog: &impl crate::BindingCatalog,
) -> error::Result<Option<Expr>> {
    let [qualifier @ .., name] = path else {
        unreachable!("nonempty column path")
    };
    let name = name.as_text();
    let unknown = || LookupError::UnknownColumn(qualified_name(path, 0, context), location, Some(path[0].span().start));
    let table_value = if location == ColumnScope::Having {
        let mut values = scope
            .grouping
            .into_iter()
            .flat_map(|grouping| grouping.keys)
            .filter_map(|key| matched_column(&key.expression, path, scope, context, catalog));
        let value = values.next();
        if value.is_some() && values.any(|other| Some(other) != value) {
            return Err(LookupError::AmbiguousColumn(
                qualified_name(path, 0, context),
                location,
                Some(path[0].span().start),
            ).into());
        }
        value.ok_or_else(unknown)
    } else {
        bind_catalog_column(path, scope, context, location, catalog)
    };
    if matches!(&table_value, Err(LookupError::QualifiedUsingColumn)) {
        return table_value.map(|value| Some(Expr::Column(value))).map_err(Into::into);
    }
    if location == ColumnScope::HavingAggregate && table_value.is_ok() {
        return table_value.map(|value| Some(Expr::Column(value))).map_err(Into::into);
    }
    let alias = if qualifier.is_empty() {
        catalog_output_column(scope, name, location, catalog)?
    } else {
        let found = scope
            .output
            .unwrap_or_default()
            .iter()
            .enumerate()
            .find(|(_, column)| matched_column(&column.expression, path, scope, context, catalog).is_some());
        found.map_or(OutputReference::Missing, |(index, column)| {
            OutputReference::Found(output(index, column))
        })
    };
    let alias = match alias {
        OutputReference::Found(expression) => Some(expression),
        OutputReference::Missing => None,
        OutputReference::NeedsParameterEquality => return Ok(None),
    };
    let rejects_alias =
        |expression: &Expr| location == ColumnScope::Group && expression.has_aggregate(scope);
    match table_value {
        Ok(value) => {
            let table = Expr::Column(value);
            if let Some(alias) = &alias {
                if location != ColumnScope::HavingAggregate
                    && !rejects_alias(alias)
                    && scope.target(alias) != &table
                {
                    if let Some(grouping) = scope.grouping {
                        grouping.warnings.borrow_mut().push(BindingWarning {
                            column: qualified_name(path, 0, context),
                            location,
                        });
                    }
                }
            }
            Ok(Some(table))
        }
        Err(error) => {
            if matches!(error, LookupError::AmbiguousColumn(..)) && location != ColumnScope::Group {
                return Err(error.into());
            }
            let Some(alias) = alias else {
                return Err(error.into());
            };
            if rejects_alias(&alias) {
                return Err(crate::diagnostic::grouping());
            }
            Ok(Some(alias))
        }
    }
}

fn matched_column(
    expression: &Expr,
    path: &[Node],
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
    catalog: &impl crate::BindingCatalog,
) -> Option<ColumnRef> {
    let Expr::Column(value) = scope.target(expression) else {
        return None;
    };
    let [qualifier @ .., name] = path else {
        return None;
    };
    match value {
        ColumnRef::Column(reference) => {
            let table = &scope.tables[reference.relation.0];
            let column = table.columns.iter()
                .find(|column| catalog.identifier_names_equal(&column.name, name.as_text()))?;
            (table.column_ref(column).identity == reference.identity && matches_qualifiers(qualifier, &table.relation, context))
                .then(|| value.clone())
        }
        ColumnRef::Coalesced { .. } => {
            (bind_catalog_column(path, scope, context, ColumnScope::Having, catalog).ok().as_ref() == Some(value))
                .then(|| value.clone())
        }
    }
}
