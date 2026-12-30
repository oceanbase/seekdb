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
use query::GroupingClause;
use sql_types::query::{GroupingElement, GroupingFactor};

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
    set_factors: Option<Vec<GroupingFactor<usize>>>,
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
                let key = if let Some(row) = node.implicit_row() {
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
        parameters: &dyn crate::BindingCatalog,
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
        let clause = match &self.set_factors {
            Some(factors) => {
                let children = scope.query.filter(|_| context.catalog_types
                    && keys.iter().any(|k| matches!(k.expression, Expr::Subquery { .. })))
                    .map(|scope| scope.state.subqueries.borrow());
                let children = children.as_deref().map_or(&[][..], Vec::as_slice);
                // A plain grouping expression identifies the first matching
                // target. Explicit aliases and ordinals can name a later,
                // equal target that another grouping set may omit.
                if keys.iter().any(|key| matches!(key.expression, Expr::OutputRef { .. })) {
                    for key in &mut keys {
                        if matches!(key.expression, Expr::OutputRef { .. }) {
                            continue;
                        }
                        if let Some((index, target)) = projection.iter().enumerate()
                            .find(|(_, target)| same_group_key(&target.expression, &key.expression, children))
                        {
                            key.expression = output(index, target);
                        }
                    }
                }
                Some(Box::new(bind_grouping_clause(&mut keys, factors, self.distinct, children)?))
            }
            None => None,
        };
        Ok(Some(Grouping {
            sets: clause.as_deref().map(expand_grouping_sets).unwrap_or_default(),
            clause,
            keys,
            dependencies: Vec::new(),
            explicit_direction,
            rollup: self.rollup,
        }))
    }
}

// Check the entire product before allocating subsets, even with DISTINCT.
fn check_grouping_set_count(factors: &[GroupingFactor<usize>]) -> error::Result<()> {
    let mut product = 1usize;
    for factor in factors {
        let mut count = 0;
        for item in &factor.elements {
            count += match item {
                GroupingElement::Simple(_) => 1,
                GroupingElement::Rollup(widths) => widths.len() + 1,
                GroupingElement::Cube(widths) if widths.len() <= 12 => 1 << widths.len(),
                GroupingElement::Cube(_) => {
                    return Err(sql_error::Diagnostic::error(
                        sql_error::SqlState::TOO_MANY_COLUMNS,
                        "CUBE is limited to 12 elements",
                    ).into());
                }
            };
            if product.saturating_mul(count) > 4096 {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::STATEMENT_TOO_COMPLEX,
                    "too many grouping sets present (maximum 4096)",
                ).into());
            }
        }
        product *= count;
    }
    Ok(())
}

// Assign a single dimension to equivalent inline keys before expanding
// GROUPING SETS and applying DISTINCT. Explicit target ordinals remain distinct.
fn same_group_key(left: &Expr, right: &Expr, children: &[query::Query<'_>]) -> bool {
    if left == right { return true; }
    match (left, right) {
        (Expr::Subquery { index: a, kind: query::SubqueryKind::Scalar, .. },
         Expr::Subquery { index: b, kind: query::SubqueryKind::Scalar, .. }) =>
            children.get(*a).zip(children.get(*b)).is_some_and(|(a, b)| same_subquery(a, b)),
        _ => false,
    }
}

fn bind_grouping_clause(
    keys: &mut Vec<SortKey>,
    factors: &[GroupingFactor<usize>],
    distinct: bool,
    children: &[query::Query<'_>],
) -> error::Result<GroupingClause> {
    check_grouping_set_count(factors)?;
    let mut inputs = std::mem::take(keys).into_iter();
    let mut tuple = |width| {
        let mut members = Vec::new();
        for key in inputs.by_ref().take(width) {
            let index = keys.iter().position(|k| same_group_key(&k.expression, &key.expression, children))
                .unwrap_or_else(|| { keys.push(key); keys.len() - 1 });
            if !members.contains(&index) {
                members.push(index);
            }
        }
        members
    };
    let factors = factors.iter().map(|factor| GroupingFactor {
        explicit_sets: factor.explicit_sets,
        elements: factor.elements.iter().map(|item| match item {
            GroupingElement::Simple(width) => GroupingElement::Simple(tuple(*width)),
            GroupingElement::Rollup(widths) => GroupingElement::Rollup(widths.iter().copied().map(&mut tuple).collect()),
            GroupingElement::Cube(widths) => GroupingElement::Cube(widths.iter().copied().map(&mut tuple).collect()),
        }).collect(),
    }).collect();
    Ok(GroupingClause { distinct, factors })
}

fn expand_grouping_sets(clause: &GroupingClause) -> Vec<Vec<usize>> {
    let union = |prefix: &[usize], suffix: &[usize]| {
        let mut set = Vec::with_capacity(prefix.len() + suffix.len());
        set.extend_from_slice(prefix);
        set.extend(suffix.iter().filter(|i| !prefix.contains(i)).copied());
        set
    };
    let mut sets = Vec::<Vec<usize>>::new();
    for factor in &clause.factors {
        let mut alternatives = Vec::new();
        for item in &factor.elements {
            match item {
                GroupingElement::Simple(members) => alternatives.push(members.clone()),
                GroupingElement::Rollup(tuples) | GroupingElement::Cube(tuples) => {
                    let start = alternatives.len();
                    alternatives.push(Vec::new());
                    for members in tuples {
                        // ROLLUP extends only its longest prefix. CUBE extends
                        // every subset of the preceding dimensions.
                        let first = if matches!(item, GroupingElement::Rollup(_)) {
                            alternatives.len() - 1
                        } else {
                            start
                        };
                        for index in first..alternatives.len() {
                            alternatives.push(union(&alternatives[index], members));
                        }
                    }
                    alternatives[start..].reverse();
                }
            }
        }
        if sets.is_empty() {
            sets = alternatives;
            continue;
        }
        let mut product = Vec::with_capacity(sets.len() * alternatives.len());
        for prefix in sets {
            for suffix in &alternatives {
                product.push(union(&prefix, suffix));
            }
        }
        sets = product;
    }
    if clause.distinct {
        let mut seen = std::collections::HashSet::new();
        sets.retain(|set| {
            let mut normalized = set.clone();
            normalized.sort_unstable();
            seen.insert(normalized)
        });
    }
    sets
}

// Scalar subqueries have occurrence-local IDs. Compare the resolved inputs,
// including the outer relation and column identities, before reusing a key.
// Walk nested probes in pairs so their local IDs are compared in their own scope.
fn same_subquery(left: &query::Query<'_>, right: &query::Query<'_>) -> bool {
    use query::RangeTableEntry::Table;
    let mut pending = vec![(left, right)];
    while let Some((left, right)) = pending.pop() {
        if left.options != right.options || left.lock != right.lock || left.lock_targets != right.lock_targets
            || left.grouping.is_some() || right.grouping.is_some()
            || left.set.is_some() || right.set.is_some()
            || !left.common_tables.is_empty() || !right.common_tables.is_empty()
            || left.relations.len() != right.relations.len()
            || !left.relations.iter().zip(&right.relations)
                .all(|pair| matches!(pair, (Table(a), Table(b)) if a == b))
            || left.sources != right.sources || left.filter != right.filter
            || left.having != right.having || left.order != right.order || left.limit != right.limit
            || left.projection.len() != right.projection.len()
            || !left.projection.iter().zip(&right.projection).all(|(a, b)|
                a.expression == b.expression && a.sql_type == b.sql_type && a.display_name == b.display_name)
            || left.subqueries.len() != right.subqueries.len()
        {
            return false;
        }
        pending.extend(left.subqueries.iter().zip(&right.subqueries));
    }
    true
}

pub(crate) fn bind_grouped_subqueries(
    projection: &mut [TargetEntry<'_>],
    order: &mut [SortKey],
    having: &mut [query::Predicate],
    grouping: &Grouping,
    children: &[query::Query<'_>],
    arguments: &mut [Expr],
) {
    if children.len() < 2 { return; }
    let keys = grouping.keys.iter().filter_map(|key| {
        let expression = match &key.expression {
            Expr::OutputRef { index, .. } => &projection.get(index.0)?.expression,
            expression => expression,
        };
        match expression {
            Expr::Subquery { index, kind: query::SubqueryKind::Scalar, .. } => Some(*index),
            _ => None,
        }
    }).collect::<Vec<_>>();
    if keys.is_empty() { return; }
    // Only references above the aggregate read a completed group value.
    // An ordinary aggregate argument must still probe its own input row.
    fn bind(expr: &mut Expr, keys: &[usize], children: &[query::Query<'_>]) {
        match expr {
            Expr::Subquery { index, kind: query::SubqueryKind::Scalar, .. } => {
                if keys.contains(index) { return; }
                let Some(child) = children.get(*index) else { return };
                if let Some(&key) = keys.iter().find(|&&key| children.get(key)
                    .is_some_and(|group| same_subquery(group, child)))
                {
                    *index = key;
                }
            }
            Expr::Aggregate(call) if call.function.is_some() => {}
            _ => expr.for_each_child_mut(|child| bind(child, keys, children)),
        }
    }
    for expression in projection.iter_mut().map(|t| &mut t.expression)
        .chain(order.iter_mut().map(|k| &mut k.expression)).chain(arguments)
    {
        bind(expression, &keys, children);
    }
    for predicate in having {
        predicate.for_each_child_mut(|expr| bind(expr, &keys, children));
    }
}

pub(crate) fn check_grouping_arguments(
    projection: &[TargetEntry<'_>],
    grouping: Option<&Grouping>,
    arguments: &[Expr],
) -> error::Result<()> {
    let matches_key = |expr: &Expr| grouping.is_some_and(|group| group.keys.iter().any(|key| {
        match &key.expression {
            Expr::OutputRef { index, .. } => projection.get(index.0).is_some_and(|entry| entry.expression == *expr),
            key => key == expr,
        }
    }));
    if !arguments.iter().all(matches_key) {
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
    catalog: &dyn crate::BindingCatalog,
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
    catalog: &dyn crate::BindingCatalog,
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
