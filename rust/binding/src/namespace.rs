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

use crate::scalar::ExpressionScope;
use std::{
    cell::Cell,
    ops::Range,
};

use parser::Node;

use crate::grouping::GroupScope;
use crate::cte::CteScope;
use crate::tail::{output_column, OutputReference};
use crate::{
    bind_query_block, matches_qualifiers, qualified_name, BindingCatalog,
    Query, ColumnScope, Expr, TargetEntry, BindingContext, QueryUse, RelationIndex, Scope,
    ScopedTable, ColumnRef,
};

/// A failed lookup can still be resolved by an outer scope, an alias or a
/// different namespace. Keep the original identifier until that choice is made.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LookupError {
    #[error("unresolved column in {1:?}")]
    UnknownColumn(Vec<u8>, ColumnScope, Option<usize>),
    #[error("ambiguous column in {1:?}")]
    AmbiguousColumn(Vec<u8>, ColumnScope, Option<usize>),
    #[error("missing column of a resolved table")]
    MissingField(Vec<u8>, usize, Option<String>),
    #[error("ambiguous table")]
    AmbiguousTable(Vec<u8>, usize),
    #[error("illegal lateral reference")]
    IllegalLateral(Vec<u8>, usize),
    #[error("illegal lateral join reference")]
    IllegalJoin(Vec<u8>, usize),
    #[error("unresolved table")]
    MissingTable(Vec<u8>, Option<usize>),
    #[error("qualified USING column")]
    QualifiedUsingColumn,
    #[error("table qualifier in set ordering")]
    SetOrderTable(Vec<u8>),
}

impl LookupError {
    pub(crate) fn missing(error: &error::Error) -> Option<&[u8]> {
        match error.downcast_ref() {
            Some(Self::UnknownColumn(name, _, _)) => Some(name),
            _ => None,
        }
    }
}

/// Only name resolution is provisional. Preserve other errors, including
/// catalog failures, without looking through their causes.
pub(crate) fn finish_lookup(error: error::Error) -> error::Error {
    use sql_error::{Diagnostic, SqlState};
    match error.downcast::<LookupError>() {
        Ok(LookupError::UnknownColumn(name, _, Some(offset))) => {
            crate::diagnostic::unknown_column(&name).at_offset(offset).into()
        }
        Ok(LookupError::UnknownColumn(name, _, None)) => sql_error::undefined_column(&name),
        Ok(LookupError::MissingField(name, offset, hint)) => {
            let mut report = Diagnostic::error(SqlState::UNDEFINED_COLUMN,
                format!("column {} does not exist", String::from_utf8_lossy(&name)));
            report.hint = hint;
            report.at_offset(offset).into()
        }
        Ok(LookupError::AmbiguousColumn(name, _, offset)) => crate::diagnostic::locate(
            Diagnostic::error(
                SqlState::AMBIGUOUS_COLUMN,
                format!("column reference \"{}\" is ambiguous", String::from_utf8_lossy(&name)),
            ).into(),
            offset,
        ),
        Ok(LookupError::IllegalJoin(name, offset)) => {
            let name = String::from_utf8_lossy(&name);
            let mut report = Diagnostic::error(
                SqlState::INVALID_COLUMN_REFERENCE,
                format!(r#"invalid reference to FROM-clause entry for table "{name}""#),
            );
            report.detail = Some("The combining JOIN type must be INNER or LEFT for a LATERAL reference.".into());
            report.at_offset(offset).into()
        }
        Ok(LookupError::IllegalLateral(name,offset)) => {
            let name=String::from_utf8_lossy(&name);
            let mut report=Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE,
                format!(r#"invalid reference to FROM-clause entry for table "{name}""#));
            report.hint=Some(format!(r#"There is an entry for table "{name}", but it cannot be referenced from this part of the query."#));
            report.at_offset(offset).into()
        }
        Ok(LookupError::AmbiguousTable(name, offset)) => Diagnostic::error(
            SqlState::AMBIGUOUS_ALIAS,
            format!("table reference \"{}\" is ambiguous", String::from_utf8_lossy(&name)),
        ).at_offset(offset).into(),
        Ok(LookupError::MissingTable(name, offset)) => {
            let report = crate::diagnostic::undefined_table(&name);
            match offset {
                Some(start) => report.at_offset(start).into(),
                None => report.into(),
            }
        }
        Ok(LookupError::QualifiedUsingColumn) => sql_error::syntax(),
        Ok(LookupError::SetOrderTable(name)) => crate::diagnostic::unsupported_relation(
            &name, "table qualifiers are not supported in the result ordering",
        ),
        Err(error) => error,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct QueryScope<'scope, 'sql> {
    pub(crate) original_sql: &'sql [u8],
    pub(crate) depth: usize,
    pub(crate) deferred_child_checks: &'scope Cell<bool>,
    pub(crate) deferred_fulltext_checks: &'scope Cell<bool>,
    pub(crate) state: &'scope crate::ParseState<'sql>,
    pub(crate) parent: Option<ParentScope<'scope, 'sql>>,
    pub(crate) ctes: Option<&'scope CteScope<'scope, 'sql>>,
    pub(crate) view: crate::ViewScope<'scope, 'sql>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum FulltextMatches {
    #[default]
    None,
    Against,
    Elastic,
}

impl QueryScope<'_, '_> {
    pub(crate) fn register_fulltext(self, kind: FulltextMatches) -> bool {
        match (self.state.fulltext.get(), kind) {
            (FulltextMatches::None, _) | (FulltextMatches::Against, FulltextMatches::Against) => {
                self.state.fulltext.set(kind);
                // The physical index lookup may fail before later clauses report diagnostics.
                self.deferred_fulltext_checks.set(true);
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ParentScope<'scope, 'sql> {
    pub(crate) namespace: &'scope Namespace<'scope, 'sql>,
    pub(crate) location: ColumnScope,
    pub(crate) lateral: bool,
}

impl ParentScope<'_, '_> {
    pub(crate) fn within_lateral(self) -> bool {
        let mut parent = Some(self);
        while let Some(scope) = parent {
            if scope.lateral {
                return true;
            }
            parent = scope.namespace.query.and_then(|frame| frame.parent);
        }
        false
    }
}

#[derive(Clone)]
pub(crate) struct RowColumn {
    /// One member of this join input, retained when USING turns the
    /// column into a coalesced expression without a Var of its own.
    pub(crate) source: RelationIndex,
    pub(crate) using_aliases: Vec<Vec<u8>>,
    pub(crate) name: Vec<u8>,
    pub(crate) value: ColumnRef,
    pub(crate) star_value: ColumnRef,
    pub(crate) visible: bool,
}

#[derive(Clone)]
pub(crate) struct FullJoinKeys {
    pub(crate) tables: Range<usize>,
    pub(crate) names: Vec<Vec<u8>>,
}

impl FullJoinKeys {
    fn contains(&self, relation: RelationIndex, name: &[u8]) -> bool {
        self.tables.contains(&relation.0)
            && self.names.iter().any(|key| key.eq_ignore_ascii_case(name))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Namespace<'scope, 'sql> {
    pub(crate) tables: &'scope Scope<'sql>,
    pub(crate) hidden_tables: Option<(usize, usize)>,
    pub(crate) write_target: bool,
    pub(crate) lateral_limits: &'scope [crate::sources::LateralLimit],
    pub(crate) rows: Option<[&'scope [RowColumn]; 2]>,
    pub(crate) full_keys: &'scope [FullJoinKeys],
    pub(crate) output: Option<&'scope [TargetEntry<'sql>]>,
    pub(crate) grouping: Option<GroupScope<'scope>>,
    pub(crate) query_aggregates: bool,
    pub(crate) query_windows: bool,
    pub(crate) named_windows: &'scope [crate::window::NamedWindow<'sql>],
    pub(crate) set_output: bool,
    pub(crate) query: Option<QueryScope<'scope, 'sql>>,
}

impl<'scope, 'sql> Namespace<'scope, 'sql> {
    pub(crate) fn from_tables(tables: &'scope Scope<'sql>) -> Self {
        Self {
            tables,
            hidden_tables: None,
            write_target: false,
            lateral_limits: &[],
            rows: None,
            full_keys: &[],
            output: None,
            grouping: None,
            query_aggregates: false,
            query_windows: false,
            named_windows: &[],
            set_output: false,
            query: None,
        }
    }

    pub(crate) fn check_lateral(&self, index: usize, offset: usize) -> Result<(), LookupError> {
        self.check_named_lateral(index, offset, None)
    }

    fn check_named_lateral(&self, index: usize, offset: usize, alias: Option<&[u8]>) -> Result<(), LookupError> {
        if self.lateral_limits.iter().any(|join| join.blocks(index, self.tables.len())) {
            let name = alias.unwrap_or_else(|| self.tables[index].relation.visible_name());
            return Err(LookupError::IllegalJoin(name.to_vec(), offset));
        }
        if self.write_target && index == 0 {
            let name = self.tables[index].relation.visible_name();
            return Err(LookupError::IllegalLateral(name.to_vec(), offset));
        }
        Ok(())
    }

    pub(crate) fn target<'a>(&'a self, expression: &'a Expr) -> &'a Expr {
        if let Expr::OutputRef { index, .. } = expression {
            &self.output.expect("bound output namespace")[index.0].expression
        } else {
            expression
        }
    }

    pub(crate) fn check_qualifier(
        &self,
        table: &ScopedTable<'_>,
        name: &[u8],
    ) -> Result<(), LookupError> {
        if self
            .full_keys
            .iter()
            .any(|keys| keys.contains(table.id, name))
        {
            Err(LookupError::QualifiedUsingColumn)
        } else {
            Ok(())
        }
    }
}

pub(crate) fn bind_subquery<'sql>(
    syntax: &'sql Node,
    scope: &Namespace<'_, 'sql>,
    context: BindingContext<'_>,
    location: ColumnScope,
    catalog: &dyn BindingCatalog,
    usage: QueryUse,
    expected: Option<usize>,
) -> error::Result<Option<Expr>> {
    let Some(frame) = scope.query else {
        return Ok(None);
    };
    let Some(query) = bind_query_block(
        syntax,
        frame.original_sql,
        context,
        catalog,
        frame.depth + 1,
        frame.deferred_child_checks,
        Some(ParentScope {
            namespace: scope,
            location,
            lateral: false,
        }),
        frame.ctes,
        frame.view,
        usage,
    )?
    else {
        return Ok(None);
    };
    defer_host_group_checks(&query, frame.deferred_child_checks);
    let width = query.projection.len();
    if let Some(expected) = expected {
        if width != expected {
            if expected == 1 && context.catalog_types && usage == QueryUse::Scalar {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                    "subquery must return only one column").at_offset(syntax.span().start).into());
            }
            let unit = if expected == 1 { "column" } else { "columns" };
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::SYNTAX_ERROR,
                format!("subquery must return {expected} {unit}"),
            ).into());
        }
    }
    let projected = (width == 1).then(|| &query.projection[0]);
    let return_type = if usage == QueryUse::Exists {
        Some(sql_types::Oid::BOOL.sql_type())
    } else {
        projected.and_then(|column| column.sql_type.clone().or_else(|| column.expression.sql_type()))
    };
    let display_width = projected.map_or(catalog_types::ColumnWidth::Default, |c| c.expression.width());
    let mut children = frame.state.subqueries.borrow_mut();
    let index = children.len();
    children.push(query);
    Ok(Some(Expr::Subquery {
        index,
        // EXISTS exposes one boolean regardless of the child projection.
        width: if usage == QueryUse::Exists { 1 } else { width },
        nullable: true,
        display_width,
        return_type,
        kind:if usage==QueryUse::Scalar {query::SubqueryKind::Scalar}else{query::SubqueryKind::Set},
    }))
}

pub(crate) fn defer_host_group_checks(query: &Query<'_>, pending: &Cell<bool>) {
    if !pending.get() {
        let output = Namespace {
            output: Some(&query.projection),
            ..Namespace::from_tables(&[])
        };
        pending.set(
            query.grouping.is_some()
                || !query.having.is_empty()
                || query
                    .projection
                    .iter()
                    .any(|column| column.expression.has_aggregate(&output)
                        || column.expression.has_window(&output))
                || query
                    .order
                    .iter()
                    .any(|key| key.expression.has_aggregate(&output)
                        || key.expression.has_window(&output)),
        );
    }
}

// Resolve a qualifier before looking at column names. A matching local
// alias hides every outer occurrence, even when it lacks the requested column.
pub(crate) fn qualified_table<'a, 'sql>(
    qualifier: &[Node],
    scope: &'a Namespace<'_, 'sql>,
    context: BindingContext<'_>,
) -> Result<Option<&'a ScopedTable<'sql>>, LookupError> {
    let mut tables = scope.tables.iter()
        .filter(|table| scope.hidden_tables.is_none_or(|(start, end)| {
            !(start..end).contains(&table.id.0)
        }))
        .filter(|table| matches_qualifiers(qualifier, &table.relation, context));
    let first = tables.next();
    if let Some(other) = tables.next() {
        return Err(LookupError::AmbiguousTable(other.relation.visible_name().to_vec(), qualifier[0].span().start));
    }
    Ok(first)
}

// Only diagnose hidden names after normal lookup has exhausted all
// enclosing scopes. A visible outer relation can still satisfy the reference.
pub(super) fn missing_from_entry(
    qualifier: &[Node],
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
) -> error::Error {
    use sql_error::{Diagnostic, SqlState};
    let (name, schema) = qualifier.split_last().expect("qualified column reference");
    let matches = |a, b| crate::table_name_matches(a, b, context);
    let label = String::from_utf8_lossy(name.as_text());
    let offset = qualifier[0].span().start;
    let mut namespace = Some(scope);
    while let Some(current) = namespace {
        for source in current.tables {
            let relation = &source.relation;
            let table = relation.named_table();
            let hidden = table.filter(|table| {
                matches(&table.name, name.as_text())
                    && schema.first().is_none_or(|s| matches(&table.schema, s.as_text()))
            });
            let inside_join = matches!(relation, crate::RangeTableEntry::Derived { joined:true, query, .. }
                if query.relations.iter().any(|input| matches(input.visible_name(), name.as_text())));
            if hidden.is_none() && !inside_join && !matches(relation.visible_name(), name.as_text()) {
                continue;
            }
            let mut report = Diagnostic::error(
                SqlState::UNDEFINED_TABLE,
                format!(r#"invalid reference to FROM-clause entry for table "{label}""#),
            );
            let visible = current.hidden_tables.is_none_or(|(start, end)| !(start..end).contains(&source.id.0));
            if let Some(alias) = hidden.and_then(|t| t.alias.as_deref()).filter(|_| visible) {
                report.hint = Some(format!(
                    r#"Perhaps you meant to reference the table alias "{}"."#, String::from_utf8_lossy(alias),
                ));
            } else {
                report.detail = Some(format!(
                    r#"There is an entry for table "{label}", but it cannot be referenced from this part of the query."#,
                ));
            }
            return report.at_offset(offset).into();
        }
        namespace = current.query.and_then(|q| q.parent).map(|parent| parent.namespace);
    }
    Diagnostic::error(
        SqlState::UNDEFINED_TABLE,
        format!(r#"missing FROM-clause entry for table "{label}""#),
    ).at_offset(offset).into()
}

pub(crate) fn bind_outer_column(
    path: &[Node],
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
    location: ColumnScope,
    missing: impl Into<error::Error>,
    catalog: &dyn crate::BindingCatalog,
) -> error::Result<Option<Expr>> {
    let qualifier = &path[..path.len() - 1];
    let qualified = context.catalog_types && !qualifier.is_empty();
    let mut parent = scope.query.and_then(|frame| frame.parent);
    let mut levels = 1;
    while let Some(current) = parent {
        if current.location == ColumnScope::Having && !context.catalog_types {
            return Ok(None);
        }
        let binding = if context.unicode_column_names || location == ColumnScope::Order {
            bind_catalog_column(path, current.namespace, context, location, catalog)
        } else {
            bind_column(path, current.namespace, context, location)
        };
        match binding {
            Ok(value) => return Ok(Some(Expr::OuterColumn { levels, value })),
            Err(LookupError::UnknownColumn(..)) => (),
            Err(error) => return Err(error.into()),
        }
        if let (true, [name], Some(builtins)) = (context.catalog_types, path, catalog.builtins()) {
            if let Some(row) = using_row(current.namespace, name, levels, context)? {
                return Ok(Some(row));
            }
            if let Some(row) = whole_row_at(current.namespace, name, builtins, levels)? {
                return Ok(Some(row));
            }
        }
        if let (false, [name]) = (context.catalog_types, path) {
            match output_column(current.namespace, name.as_text(), location)? {
                OutputReference::Found(Expr::OutputRef {
                    index,
                    return_type,
                    nullable,
                    display_width,
                }) => {
                    let expression = &current.namespace.output.unwrap()[index.0].expression;
                    if expression.has_aggregate(current.namespace)
                        || expression.has_window(current.namespace)
                    {
                        return Ok(None);
                    }
                    return Ok(Some(Expr::OuterOutput {
                        levels,
                        index,
                        return_type,
                        nullable,
                        display_width,
                    }));
                }
                OutputReference::NeedsParameterEquality => return Ok(None),
                OutputReference::Missing => (),
                _ => unreachable!("an output name refers to an output slot"),
            }
        }
        parent = current.namespace.query.and_then(|frame| frame.parent);
        levels += 1;
    }
    if qualified {
        return Err(missing_from_entry(qualifier, scope, context));
    }
    let missing = missing.into();
    if context.catalog_types && !qualified {
        if let Some(name) = LookupError::missing(&missing) {
            let mut matches = scope.tables.iter().filter(|t| t.columns.iter().any(|c|
                t.requires_qualifier(c) && c.name == name));
            if let Some(first) = matches.next() {
                let mut report = crate::diagnostic::unknown_column(name);
                let column = String::from_utf8_lossy(name);
                if matches.next().is_some() {
                    report.detail = Some(format!(r#"There are columns named "{column}", but they are in tables that cannot be referenced from this part of the query."#));
                    report.hint = Some("Try using a table-qualified name.".into());
                } else {
                    let table = String::from_utf8_lossy(first.relation.visible_name());
                    report.detail = Some(format!(r#"There is a column named "{column}" in table "{table}", but it cannot be referenced from this part of the query."#));
                    report.hint = Some("To reference that column, you must use a table-qualified name.".into());
                }
                return Err(report.at_offset(path[0].span().start).into());
            }
        }
    }
    if context.catalog_types && !context.view_definition && scope.query.is_some() && levels == 1 {
        if let Some(name) = LookupError::missing(&missing) {
            if let Some(hint) = crate::diagnostic::column_hint(name, scope.tables) {
                let mut report = crate::diagnostic::unknown_column(name);
                report.hint = Some(hint);
                return Err(report.at_offset(path[0].span().start).into());
            }
        }
    }
    Err(missing)
}

pub(crate) fn bind_column(
    path: &[Node],
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
    location: ColumnScope,
) -> Result<ColumnRef, LookupError> {
    bind_column_matching(path, scope, context, location, &context.identifier_names_equal)
}

pub(crate) fn bind_catalog_column(
    path: &[Node],
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
    location: ColumnScope,
    catalog: &dyn crate::BindingCatalog,
) -> Result<ColumnRef, LookupError> {
    bind_column_matching(path, scope, context, location, &|left, right| {
        catalog.identifier_names_equal(left, right)
    })
}

fn bind_column_matching(
    path: &[Node],
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
    location: ColumnScope,
    names_equal: &impl Fn(&[u8], &[u8]) -> bool,
) -> Result<ColumnRef, LookupError> {
    let value = resolve_column(path, scope, context, location, names_equal)?;
    match &value {
        ColumnRef::Column(var) => scope.check_lateral(var.relation.0, path[0].span().start)?,
        ColumnRef::Coalesced { .. } => {
            if let Some(column) = scope.rows.into_iter().flatten().flatten().find(|c| c.value == value) {
                let name = if path.len() == 1 { &b"unnamed_join"[..] } else { path[0].as_text() };
                scope.check_named_lateral(column.source.0, path[0].span().start, Some(name))?;
            }
        }
    }
    Ok(value)
}

fn resolve_column(
    path: &[Node], scope: &Namespace<'_, '_>, context: BindingContext<'_>,
    location: ColumnScope, names_equal: &impl Fn(&[u8], &[u8]) -> bool,
) -> Result<ColumnRef, LookupError> {
    let [qualifier @ .., name] = path else {
        unreachable!("nonempty column path")
    };
    if scope.set_output {
        if let Some(table) = qualifier.last() {
            let name = table.as_text();
            return Err(LookupError::SetOrderTable(if context.lowercase_table_names {
                (context.fold_identifier)(name)
            } else {
                name.to_vec()
            }));
        }
    }
    let name = name.as_text();
    let diagnostic = || {
        qualified_name(
            path,
            if context.lowercase_table_names {
                qualifier.len()
            } else {
                0
            },
            context,
        )
    };
    if qualifier.is_empty() {
        if let Some(rows) = scope.rows {
            return unique(
                rows.into_iter()
                    .flatten()
                    .filter(|column| names_equal(&column.name, name))
                    .map(|column| column.value.clone()),
                diagnostic,
                location,
                Some(path[0].span().start),
            );
        }
    }
    if let ([alias], Some(rows)) = (qualifier, scope.rows) {
        let matches = |column: &&RowColumn| column.using_aliases.iter()
            .any(|a| crate::table_name_matches(a, alias.as_text(), context));
        let mut columns = rows.into_iter().flatten().filter(matches).peekable();
        if columns.peek().is_some() {
            return unique(columns.filter(|c| names_equal(&c.name, name)).map(|c| c.value.clone()),
                diagnostic, location, Some(path[0].span().start)).map_err(|error| match error {
                    LookupError::UnknownColumn(name, _, _) => LookupError::MissingField(name, path[0].span().start, None),
                    other => other,
                });
        }
    }
    if context.catalog_types && !qualifier.is_empty() {
        let table = qualified_table(qualifier, scope, context)?
            .ok_or_else(|| LookupError::UnknownColumn(diagnostic(), location, Some(path[0].span().start)))?;
        let value = unique(table.columns.iter().filter(|column| names_equal(&column.name, name))
            .map(|column| table.column_ref(column)), diagnostic, location, Some(path[0].span().start))
            .map_err(|error| match error {
                LookupError::UnknownColumn(full, _, _) => {
                    let hint = if scope.query.is_some() && !context.view_definition {
                        let visible = scope.tables.iter().filter(|t| scope.hidden_tables
                            .is_none_or(|(start,end)| !(start..end).contains(&t.id.0)));
                        crate::diagnostic::suggest_qualified(Some(table.relation.visible_name()), name,
                            visible.flat_map(|t| t.columns.iter()
                                .filter(|c| c.visibility == crate::ColumnVisibility::Visible)
                                .map(move |c| (t.relation.visible_name(), c.name.as_slice()))))
                    } else { None };
                    LookupError::MissingField(full, path[0].span().start, hint)
                }
                LookupError::AmbiguousColumn(_, scope, offset) =>
                    LookupError::AmbiguousColumn(name.to_vec(), scope, offset),
                other => other,
            })?;
        return Ok(ColumnRef::Column(value));
    }
    let (table, value) = unique(
        scope.tables.iter()
            .filter(|table| scope.hidden_tables.is_none_or(|(start, end)| {
                !(start..end).contains(&table.id.0)
            }))
            .filter(|table| !table.qualified_only || !qualifier.is_empty())
            .filter(|table| matches_qualifiers(qualifier, &table.relation, context))
            .flat_map(|table| {
                table.columns.iter()
                    .filter(move |column| names_equal(&column.name, name)
                        && (!qualifier.is_empty() || !table.requires_qualifier(column)))
                    // Derived tables and FROM functions can expose multiple
                    // columns with the same name even within a single range.
                    .take(if context.catalog_types && matches!(table.relation,
                        crate::RangeTableEntry::Derived { .. }
                        | crate::RangeTableEntry::Generator { function_source: true, .. })
                    {
                        2
                    } else { 1 })
                    .filter_map(move |column| {
                        let reference = table.column_ref(column);
                        if matches!(&table.relation, crate::RangeTableEntry::Generator { function_source: false, .. }) {
                            let projected = location == ColumnScope::Order && !qualifier.is_empty()
                                && scope.output.is_some_and(|outputs| outputs.iter().any(|column| {
                                    matches!(&column.expression, Expr::Column(ColumnRef::Column(output))
                                        if output.relation == reference.relation && output.identity == reference.identity)
                                }));
                            if !projected {
                                return None;
                            }
                        }
                        Some((table, reference))
                    })
            }),
        diagnostic,
        location,
        Some(path[0].span().start),
    )?;
    if !qualifier.is_empty() {
        scope.check_qualifier(table, name)?;
    }
    Ok(ColumnRef::Column(value))
}

pub(crate) fn unique<T>(
    mut matches: impl Iterator<Item = T>,
    name: impl Fn() -> Vec<u8>,
    location: ColumnScope,
    offset: Option<usize>,
) -> Result<T, LookupError> {
    let first = matches
        .next()
        .ok_or_else(|| LookupError::UnknownColumn(name(), location, offset))?;
    if matches.next().is_some() {
        return Err(LookupError::AmbiguousColumn(name(), location, offset));
    }
    Ok(first)
}

/// An explicit r.* in an expression selects the relation even if one of
/// its columns has the same name. Preserve the level on each whole-row field.
/// USING AS names the merged keys only. Keep their labels and bound
/// expressions, including coalesced keys and nullable outer-join inputs.
pub(crate) fn using_row(
    scope: &Namespace<'_, '_>, alias: &Node, levels: usize, context: BindingContext<'_>,
) -> error::Result<Option<Expr>> {
    let name = alias.as_text();
    let Some(rows) = scope.rows else { return Ok(None) };
    let mut fields = Vec::new();
    let mut operands = Vec::new();
    for col in rows.into_iter().flatten() {
        if !col.using_aliases.iter().any(|a| crate::table_name_matches(a, name, context)) { continue; }
        scope.check_named_lateral(col.source.0, alias.span().start, Some(name))?;
        fields.push((String::from_utf8(col.name.clone())?, col.value.descriptor().sql_type.clone()));
        operands.push(if levels == 0 { Expr::Column(col.value.clone()) }
            else { Expr::OuterColumn { levels, value: col.value.clone() } });
    }
    if fields.is_empty() { return Ok(None); }
    Ok(Some(Expr::Call {
        function: query::Function::Record, operands: operands.into(), sql: None, nullable: false,
        return_type: sql_types::SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?,
    }))
}

pub(crate) fn whole_row_at(
    scope: &Namespace<'_, '_>, name: &Node, builtins: &dyn crate::catalog::Builtins, levels: usize,
) -> error::Result<Option<Expr>> {
    let Some(mut row) = crate::overload::whole_row(scope.tables, name.as_text(), builtins)? else { return Ok(None) };
    if let Expr::Call { function: query::Function::WholeRow(range, _), .. } = &row {
        scope.check_lateral(range.0, name.span().start)?;
    }
    if levels != 0 {
        let Expr::Call { function: query::Function::WholeRow(_, depth), operands, .. } = &mut row else {
            return Ok(None);
        };
        *depth = levels;
        for field in operands {
            let Expr::Column(value) = field else {return Ok(None)};
            *field = Expr::OuterColumn { levels, value: value.clone() };
        }
    }
    Ok(Some(row))
}

/// A non-lateral FROM item has no sibling namespace for name resolution.
/// Only after lookup has failed, consult that namespace for diagnostics.
/// Never suggest LATERAL for the target of UPDATE FROM or DELETE USING.
pub(super) fn hidden_source(
    error: error::Error,
    query: &Node,
    scope: &Namespace<'_, '_>,
    context: BindingContext<'_>,
    catalog: &dyn crate::BindingCatalog,
) -> error::Error {
    use sql_error::{Diagnostic, LocatedDiagnostic, SqlState};
    let offset = if let Some(report) = error.downcast_ref::<LocatedDiagnostic>() {
        if !matches!(
            report.diagnostic.state,
            SqlState::UNDEFINED_COLUMN | SqlState::UNDEFINED_TABLE
        ) {
            return error;
        }
        report.offset
    } else if let Some(
        LookupError::UnknownColumn(_, _, Some(pos)) | LookupError::MissingTable(_, Some(pos)),
    ) = error.downcast_ref::<LookupError>()
    {
        *pos
    } else {
        return error;
    };
    let Some(path) = query
        .find_column_reference(|parts| parts.first().is_some_and(|p| p.span().start == offset))
        .and_then(Node::column_path)
    else {
        return error;
    };
    let Ok(ColumnRef::Column(var)) =
        resolve_column(path, scope, context, ColumnScope::From, &|a, b| {
            catalog.identifier_names_equal(a, b)
        })
    else {
        return error;
    };
    let Some(source) = scope.tables.iter().find(|t| t.id == var.relation) else {
        return error;
    };
    let name = String::from_utf8_lossy(source.relation.visible_name());
    let (mut report, kind) = if let [field] = path {
        let mut report = crate::diagnostic::unknown_column(field.as_text());
        let column = String::from_utf8_lossy(field.as_text());
        report.detail = Some(format!(
            r#"There is a column named "{column}" in table "{name}", but it cannot be referenced from this part of the query."#
        ));
        (report, "column")
    } else {
        let mut report = Diagnostic::error(
            SqlState::UNDEFINED_TABLE,
            format!(r#"invalid reference to FROM-clause entry for table "{name}""#),
        );
        report.detail = Some(format!(
            r#"There is an entry for table "{name}", but it cannot be referenced from this part of the query."#
        ));
        (report, "table")
    };
    if !scope.write_target || var.relation.0 != 0 {
        report.hint = Some(format!(
            "To reference that {kind}, you must mark this subquery with LATERAL."
        ));
    }
    report.at_offset(offset).into()
}
