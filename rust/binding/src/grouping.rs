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
    set_factors: Option<Vec<(bool, Vec<usize>)>>,
    distinct: bool,
}

enum GroupKey<'sql> {
    Position(i64),
    Expression(OperandInput<'sql>),
    NestedRow,
}

impl<'sql> GroupingInput<'sql> {
    pub(crate) fn read(grouping: ParsedGrouping<'sql>, context: BindingContext<'_>) -> Option<Self> {
        let mut keys = Vec::new();
        let set_factors = grouping.set_factors();
        for sort in grouping.keys() {
            let mut pending = vec![(sort.expression, 0)];
            while let Some((node, depth)) = pending.pop() {
                let key = if let Some(row) = node.row_expression() {
                    if set_factors.is_some() { return None; }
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
            set_factors,
            distinct: grouping.distinct(),
        })
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        parameters: &impl crate::BindingCatalog,
        query: parser::query::Query<'sql>,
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
                    if column.expression.has_window(scope) {
                        let offset = query.projections().nth(index).map(|item| item.expression().span().start);
                        return Err(crate::diagnostic::locate(
                            crate::diagnostic::window("window functions are not allowed in GROUP BY"), offset));
                    }
                    if column.expression.has_aggregate(scope) {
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
                comparison: sql_types::query::SortComparison::Default,
                expression,
                descending,
                nulls_first: match sort.nulls {
                    NullPlacement::First => true,
                    NullPlacement::Last => false,
                    NullPlacement::Default if context.catalog_types => descending,
                    NullPlacement::Default => !descending,
                },
            });
        }
        let mut sets = Vec::new();
        if let Some(factors) = &self.set_factors {
            let mut inputs = std::mem::take(&mut keys).into_iter();
            sets.push(Vec::<usize>::new());
            for (rollup, sizes) in factors {
                let count = sizes.len() + usize::from(*rollup);
                if sets.len().saturating_mul(count) > 4096 {
                    return Err(sql_error::Diagnostic::error(
                        sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                        "too many grouping sets present (maximum 4096)",
                    ).into());
                }
                let mut alternatives = Vec::with_capacity(count);
                let mut members = Vec::new();
                if *rollup {
                    alternatives.push(Vec::new());
                }
                for &size in sizes {
                    if !rollup {
                        members.clear();
                    }
                    for key in inputs.by_ref().take(size) {
                        let index = keys.iter().position(|k| k.expression == key.expression)
                            .unwrap_or_else(|| { keys.push(key); keys.len() - 1 });
                        if !members.contains(&index) {
                            members.push(index);
                        }
                    }
                    alternatives.push(members.clone());
                }
                if *rollup {
                    alternatives.reverse();
                }
                let mut product = Vec::with_capacity(sets.len() * count);
                for prefix in sets {
                    for suffix in &alternatives {
                        let mut set = prefix.clone();
                        set.extend(suffix.iter().filter(|i| !prefix.contains(i)).copied());
                        product.push(set);
                    }
                }
                sets = product;
            }
            if self.distinct {
                let mut seen = std::collections::HashSet::new();
                sets.retain(|set| {
                    let mut normalized = set.clone();
                    normalized.sort_unstable();
                    seen.insert(normalized)
                });
            }
        }
        Ok(Some(Grouping {
            sets,
            keys,
            dependencies: Vec::new(),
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

/// Check post-aggregation expressions, respecting grouped expressions as
/// units and non-deferrable primary keys common to every grouping set.
pub(crate) fn check_columns(
    syntax: parser::query::Query<'_>,
    scope: &Namespace<'_, '_>,
    grouping: Option<&mut Grouping>,
    having: &[query::Predicate],
    order: &[SortKey],
    catalog: &dyn crate::catalog::Builtins,
) -> error::Result<()> {
    let projection = scope.output.unwrap_or_default();
    if grouping.is_none() && having.is_empty()
        && !projection.iter().any(|item| item.expression.contains_aggregate())
        && !order.iter().any(|key| key.expression.contains_aggregate())
    {
        return Ok(());
    }
    let keys = grouping.as_deref().into_iter().flat_map(|g| &g.keys)
        .map(|key| scope.target(&key.expression)).collect::<Vec<_>>();
    let mut dependent = Vec::new();
    let mut check = |expr: &Expr, source: Option<&Node>| -> error::Result<()> {
        expr.try_for_each_ungrouped(&keys, &mut |var| {
            let index = var.relation.0;
            if dependent.iter().any(|(id, _)| *id == var.relation) {
                return Ok(());
            }
            let table = &scope.tables[index];
            if let (Some(group), query::RangeTableEntry::Table(relation)) = (grouping.as_deref(), &table.relation) {
                let grouped = keys.iter().enumerate().filter_map(|(i, key)| {
                    let Expr::Column(ColumnRef::Column(column)) = key else { return None };
                    if column.relation != var.relation || group.rollup
                        || !group.sets.iter().all(|set| set.contains(&i))
                    {
                        return None;
                    }
                    column.catalog_id()
                }).collect::<Vec<_>>();
                if !grouped.is_empty() {
                    if let Some(constraint) = catalog.grouping_constraint(relation.id, &grouped)? {
                        dependent.push((var.relation, constraint));
                        return Ok(());
                    }
                }
            }
            let Some(column) = table.columns.iter().find(|c| table.column_ref(c).identity == var.identity) else {
                return Err(sql_error::unsupported());
            };
            let name = String::from_utf8_lossy(&column.name);
            let alias = String::from_utf8_lossy(table.relation.visible_name());
            let mut report = sql_error::Diagnostic::error(sql_error::SqlState::GROUPING_ERROR,
                format!(r#"column "{alias}.{name}" must appear in the GROUP BY clause or be used in an aggregate function"#));
            if matches!(expr, Expr::Aggregate(a) if a.function.and_then(|f| sql_types::postgres::builtins::procedure::ordered_set(f.oid)).is_some()) {
                report.detail = Some("Direct arguments of an ordered-set aggregate must use only grouped columns.".into());
            }
            let pos = source.map(|node| {
                node.find_column_reference(|path| {
                    path.last().is_some_and(|field| field.as_text() == column.name)
                        && (path.len() == 1 || path[path.len()-2].as_text() == alias.as_bytes())
                }).unwrap_or(node).span().start
            });
            Err(crate::diagnostic::locate(report.into(), pos))
        })
    };
    let mut items = syntax.projections().map(|item| item.expression().as_node()).peekable();
    for item in projection {
        if !item.from_star {
            while items.peek().is_some_and(|node| node.wildcard_path().is_some()) {
                items.next();
            }
        }
        let node = if item.from_star { items.peek().copied() } else { items.next() };
        check(&item.expression, node)?;
    }
    let mut sorts = syntax.order();
    for key in order {
        check(&key.expression, sorts.next().map(|sort| sort.expression))?;
    }
    for predicate in having {
        predicate.try_for_each_child(|expr| check(expr, syntax.having().map(parser::AstExpr::as_node)))?;
    }
    if let Some(group) = grouping {
        group.dependencies = dependent;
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
                // PostgreSQL GROUP BY silently prefers the input column.
                if !context.catalog_types && location != ColumnScope::HavingAggregate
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
