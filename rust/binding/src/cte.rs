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
use std::collections::HashSet;

use parser::{
    JoinKind, Node, SetOperator,
    query::{CommonTable, Query as ParsedQuery, WithClause},
};

use crate::{
    BindingCatalog, Query, SetOperation, Column, Expr, TargetEntry,
    OutputTarget, BindingContext, QueryUse, SetInput, bind_query_block, bind_query_with_output,
    namespace::{QueryScope, defer_host_group_checks},
    output::bind_target,
    set::finish_set,
    sources::query_output_column,
    table_name_matches,
    tail::{TailInput, TailScope},
};

pub use query::{CommonTableExpr, CommonTableRef};

pub(crate) struct CteScope<'scope, 'sql> {
    entries: CteEntries<'scope, 'sql>,
    parent: Option<&'scope CteScope<'scope, 'sql>>,
}

enum CteEntries<'scope, 'sql> {
    Definitions(&'scope [CommonTableExpr<'sql>]),
    WorkingTable(&'sql [u8], &'scope [Column]),
}

pub(crate) enum CteReference {
    Definition(CommonTableRef),
    WorkingTable,
}

impl<'scope, 'sql> CteScope<'scope, 'sql> {
    pub(crate) fn definitions(
        definitions: &'scope [CommonTableExpr<'sql>],
        parent: Option<&'scope Self>,
    ) -> Self {
        Self {
            entries: CteEntries::Definitions(definitions),
            parent,
        }
    }
}

impl CteScope<'_, '_> {
    pub(crate) fn find(
        &self,
        name: &[u8],
        context: BindingContext<'_>,
    ) -> Option<(CteReference, &[Column])> {
        let mut scope = Some(self);
        let mut levels = 0;
        while let Some(current) = scope {
            match current.entries {
                CteEntries::Definitions(definitions) => {
                    if let Some((index, definition)) = definitions
                        .iter()
                        .enumerate()
                        .find(|(_, definition)| table_name_matches(name, &definition.name, context))
                    {
                        return Some((
                            CteReference::Definition(CommonTableRef { levels, index }),
                            &definition.columns,
                        ));
                    }
                    levels += 1;
                }
                CteEntries::WorkingTable(working_name, columns)
                    if table_name_matches(name, working_name, context) =>
                {
                    return Some((CteReference::WorkingTable, columns));
                }
                CteEntries::WorkingTable(..) => {}
            }
            scope = current.parent;
        }
        None
    }
}

pub(crate) fn bind_common_tables<'sql, C: BindingCatalog>(
    clause: WithClause<'sql>,
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<Vec<CommonTableExpr<'sql>>>> {
    let tables = clause.definitions();
    let mut definitions: Vec<CommonTableExpr<'sql>> = Vec::with_capacity(tables.len());
    for table in tables {
        let materialized = table.materialized;
        let name = table.name.as_text();
        if !crate::supported_identifier(name) {
            return Ok(None);
        }
        if definitions
            .iter()
            .any(|definition| table_name_matches(name, &definition.name, context))
        {
            return Err(crate::diagnostic::duplicate_table(name));
        }
        let visible = CteScope::definitions(&definitions, frame.ctes);
        let ctes = if definitions.is_empty() {
            frame.ctes
        } else {
            Some(&visible)
        };
        let column_aliases: Vec<_> = table.columns.iter().map(Node::as_text).collect();
        let Some(syntax) = table.query.as_query() else {
            return Ok(None);
        };
        let output = if context.allow_into && syntax.has_into() {
            let Some(output) = bind_target(table.query, context) else {
                return Ok(None);
            };
            output
        } else {
            None
        };
        let query = if clause.is_recursive() && self_references(syntax, name, context) > 0 {
            let state = crate::ParseState::default();
            let frame = QueryScope {
                depth: frame.depth + 1,
                ctes,
                state: &state,
                ..frame
            };
            bind_recursive_table(table, &column_aliases, frame, context, catalog, output)?
        } else {
            bind_query_with_output(
                table.query,
                frame.original_sql,
                context,
                catalog,
                frame.depth + 1,
                frame.deferred_child_checks,
                frame.parent,
                ctes,
                frame.view,
                QueryUse::Select,
                None,
                output,
            )?
        };
        let Some(query) = query else {
            return Ok(None);
        };
        defer_host_group_checks(&query, frame.deferred_child_checks);
        if matches!(query.output_target, Some(OutputTarget::File(_))) {
            // File destination validation can precede diagnostics in the outer query.
            frame.deferred_child_checks.set(true);
        }
        if projects_into_variables(&query)
            && query
                .projection
                .iter()
                .any(|column| column.expression.operand_type().is_none())
        {
            return Ok(None);
        }
        let Some(columns) = table_columns(&query, &column_aliases, context)? else {
            return Ok(None);
        };
        definitions.push(CommonTableExpr {
            materialized,
            name: name.into(),
            query,
            column_aliases: column_aliases.into_iter().map(Into::into).collect(),
            columns,
        });
    }
    Ok(Some(definitions))
}

fn projects_into_variables(query: &Query<'_>) -> bool {
    matches!(query.output_target, Some(OutputTarget::Variables(_)))
        && query.set.as_ref().is_none_or(|set| matches!(set.input, SetInput::Recursive(..)))
}

fn table_columns(
    query: &Query<'_>,
    aliases: &[&[u8]],
    context: BindingContext<'_>,
) -> error::Result<Option<Vec<Column>>> {
    let mut names = HashSet::with_capacity(aliases.len());
    for alias in aliases {
        if !crate::supported_identifier(alias) || alias.len() > 128 {
            return Ok(None);
        }
        if !names.insert(alias.to_vec()) {
            return Err(crate::diagnostic::duplicate_column(alias));
        }
    }
    let generated = match query.set.as_ref().map(|s| &s.input) {
        Some(SetInput::Recursive(_, Some(t))) => t.width(),
        _ => 0,
    };
    if !aliases.is_empty() && aliases.len() + generated != query.projection.len() {
        return Err(crate::diagnostic::query_width());
    }
    let rollup = query
        .grouping
        .as_ref()
        .is_some_and(|grouping| grouping.rollup);
    let output_names = query.projection.iter().enumerate().map(|(index, output)| {
        aliases.get(index).copied().unwrap_or(&output.display_name)
    });
    let mut implicit_names = crate::sources::OutputNames::new(output_names.clone(), context);
    let mut columns = Vec::with_capacity(query.projection.len());
    for (index, (output, name)) in query.projection.iter().zip(output_names).enumerate() {
        if std::str::from_utf8(name).is_err() {
            return Ok(None);
        }
        if aliases.is_empty() && !implicit_names.insert(name) {
            return Err(crate::diagnostic::duplicate_column(name));
        }
        let Some(column) = query_output_column(output, index, name, rollup) else {
            return Ok(None);
        };
        columns.push(column);
    }
    Ok(Some(columns))
}

fn self_references(query: ParsedQuery<'_>, name: &[u8], context: BindingContext<'_>) -> usize {
    query
        .relations()
        .filter(|relation| {
            relation.schema.is_none()
                && table_name_matches(relation.name.as_text(), name, context)
        })
        .count()
}

fn working_table_sources(
    query: ParsedQuery<'_>,
    name: &[u8],
    context: BindingContext<'_>,
) -> (usize, bool) {
    let mut pending: Vec<_> = query
        .sources()
        .iter()
        .map(|source| (source, false))
        .collect();
    let mut count = 0;
    let mut illegal_join = false;
    while let Some((source, null_side)) = pending.pop() {
        if let Some(join) = source.as_joined_table() {
            pending.push((
                join.left,
                matches!(join.kind, JoinKind::Right | JoinKind::Full),
            ));
            pending.push((
                join.right,
                matches!(join.kind, JoinKind::Left | JoinKind::Full),
            ));
        } else if source.table_relation().is_some_and(|table| {
            table.schema.is_none() && table_name_matches(table.name.as_text(), name, context)
        }) {
            count += 1;
            illegal_join |= null_side;
        }
    }
    (count, illegal_join)
}

/// Split a recursive UNION or UNION ALL into a seed and a
/// single reference to the work table. Non-recursive siblings do not iterate.
pub fn recursive_terms<'sql>(
    table: &CommonTable<'sql>,
    context: BindingContext<'_>,
) -> error::Result<Option<(&'sql Node, &'sql Node)>> {
    let Some(syntax) = table.query.as_query() else { return Ok(None) };
    let name = table.name.as_text();
    let traversal = table.search.is_some() || table.cycle.is_some();
    if self_references(syntax, name, context) == 0 {
        if traversal {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                "WITH query is not recursive").at_offset(table.name.span().start).into());
        }
        return Ok(None);
    }
    let Some(set) = syntax.set_query() else {
        return Err(crate::diagnostic::invalid_recursion("recursive query requires UNION"));
    };
    let [anchor, step] = set.operands else { return Err(sql_error::unsupported()) };
    if !matches!(set.operator, SetOperator::UnionAll | SetOperator::Union) || syntax.with_clause().definitions().len() != 0
        || !syntax.has_only_binding_clauses(false) || syntax.limit().is_some() || syntax.order().len() != 0 {
        return Err(sql_error::unsupported());
    }
    let seed = anchor.as_query().ok_or_else(sql_error::unsupported)?;
    if self_references(seed, name, context) > 0 {
        return Err(crate::diagnostic::invalid_recursion("recursive reference in the non-recursive term"));
    }
    let term = step.as_query().ok_or_else(sql_error::unsupported)?;
    if traversal {
        use sql_error::{Diagnostic, SqlState};
        if seed.set_query().is_some() {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "with a SEARCH or CYCLE clause, the left side of the UNION must be a SELECT").into());
        }
        if term.set_query().is_some() {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                "with a SEARCH or CYCLE clause, the right side of the UNION must be a SELECT").into());
        }
        if working_table_sources(term, name, context).0 == 0
            || term.with_clause().definitions().any(|c| table_name_matches(c.name.as_text(), name, context))
        {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, format!(
                r#"with a SEARCH or CYCLE clause, the recursive reference to WITH query "{}" must be at the top level of its right-hand SELECT"#,
                String::from_utf8_lossy(name))).into());
        }
    }
    // A nested WITH can read the current working table. Repeated
    // references to its output still use that single recursive scan.
    let mut direct = 0;
    let mut illegal = false;
    for block in std::iter::once(term).chain(term.with_clause().definitions()
        .filter_map(|definition| definition.query.as_query()))
    {
        let (count, nullable) = working_table_sources(block, name, context);
        direct += count;
        illegal |= nullable;
    }
    if direct != 1 || illegal || self_references(term, name, context) != 1 {
        return Err(crate::diagnostic::invalid_recursion("invalid recursive reference"));
    }
    Ok(Some((anchor, step)))
}

fn bind_recursive_table<'sql, C: BindingCatalog>(
    table: CommonTable<'sql>,
    aliases: &[&[u8]],
    frame: QueryScope<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
    output: Option<OutputTarget<'sql>>,
) -> error::Result<Option<Query<'sql>>> {
    let syntax = table.query.as_query().expect("CTE query");
    if !syntax.has_only_binding_clauses(output.is_some()) || syntax.contains_with_clause() {
        return Ok(None);
    }
    let name = table.name.as_text();
    let Some(set) = syntax.set_query() else {
        return if working_table_sources(syntax, name, context).0 == 0 {
            // A nested set may have its own anchor. Preserve the nested reference diagnostic.
            Ok(None)
        } else {
            Err(crate::diagnostic::invalid_recursion("recursive query requires UNION"))
        };
    };
    let [anchor, step] = set.operands else {
        return Ok(None);
    };
    let anchor_syntax = anchor.as_query().expect("set operand");
    let step_syntax = step.as_query().expect("set operand");
    if self_references(anchor_syntax, name, context) > 0 {
        return Err(crate::diagnostic::invalid_recursion(if anchor_syntax.set_query().is_some() {
            "recursive reference in multiple branches"
        } else {
            "recursive reference in the non-recursive term"
        }));
    }
    let Some(anchor) = bind_query_block(
        anchor,
        frame.original_sql,
        context,
        catalog,
        frame.depth + 1,
        frame.deferred_child_checks,
        frame.parent,
        frame.ctes,
        frame.view,
        QueryUse::Select,
    )?
    else {
        return Ok(None);
    };
    defer_host_group_checks(&anchor, frame.deferred_child_checks);
    let Some(mut working_columns) = table_columns(&anchor, aliases, context)? else {
        return Ok(None);
    };
    let mut names = crate::sources::OutputNames::new(aliases.iter().copied(), context);
    for alias in aliases {
        if !names.insert(alias) {
            return Err(crate::diagnostic::duplicate_column(alias));
        }
    }
    for (column, output) in working_columns.iter_mut().zip(&anchor.projection) {
        if crate::set::is_null_output(&output.expression) {
            column.column_type =
                ::sql_types::ColumnDesc::new(::sql_types::SqlType::varbinary(0), true);
        } else if column.column_type.sql_type.is_null() {
            return Ok(None);
        }
        column.column_type.nullable = true;
    }
    let (direct, illegal_join) = working_table_sources(step_syntax, name, context);
    if direct != self_references(step_syntax, name, context) {
        if direct == 0 && step_syntax.sources().is_empty() {
            return Ok(None);
        }
        return Err(crate::diagnostic::invalid_recursion("recursive reference inside a subquery"));
    }
    if direct == 0 || step_syntax.set_query().is_some() {
        return Ok(None);
    }
    if illegal_join {
        return Err(crate::diagnostic::invalid_recursion("recursive reference on the nullable side of an outer join"));
    }
    let working = CteScope {
        entries: CteEntries::WorkingTable(name, &working_columns),
        parent: frame.ctes,
    };
    let Some(step) = bind_query_block(
        step,
        frame.original_sql,
        context,
        catalog,
        frame.depth + 1,
        frame.deferred_child_checks,
        frame.parent,
        Some(&working),
        frame.view,
        QueryUse::Select,
    )?
    else {
        return Ok(None);
    };
    if !matches!(set.operator, SetOperator::Union | SetOperator::UnionAll) {
        return Err(crate::diagnostic::invalid_recursion("recursive query requires UNION"));
    }
    if direct != 1 {
        return Err(crate::diagnostic::invalid_recursion("recursive reference must appear exactly once"));
    }
    let scope = crate::namespace::Namespace::from_tables(&[]);
    if step.options.distinct
        || step.grouping.is_some()
        || !step.having.is_empty()
        || !step.order.is_empty()
        || step.limit.is_some()
        || syntax.limit().is_some()
        || step
            .projection
            .iter()
            .any(|column| column.expression.has_aggregate(&scope)
                || column.expression.has_window(&scope))
    {
        return Err(crate::diagnostic::invalid_recursion("invalid recursive term"));
    }
    if working_columns.len() != step.projection.len() {
        return Err(crate::diagnostic::query_width());
    }
    if matches!(output, Some(OutputTarget::File(_))) {
        frame.deferred_child_checks.set(true);
    }
    let Some(tail) = TailInput::read(syntax.order(), syntax.limit(), context, TailScope::Select)
    else {
        return Ok(None);
    };
    let mut generated = Vec::new();
    let traversal = if table.search.is_some() || table.cycle.is_some() {
        use sql_types::Oid;
        let names = working_columns.iter().map(|c| c.name.as_slice()).collect::<Vec<_>>();
        let (search_keys, cycle_keys) = traversal_columns(&table, &names)?;
        let mut spec = query::TraversalSpec { search: None, cycle: None };
        if let Some(s) = table.search {
            let ty = if s.breadth {
                let mut fields = vec![("*DEPTH*".into(), Oid::INT8.sql_type())];
                for &i in &search_keys {
                    fields.push((std::str::from_utf8(names[i])?.to_owned(), working_columns[i].column_type.sql_type.clone()));
                }
                sql_types::SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?
            } else { Oid::RECORD_ARRAY.sql_type() };
            generated.push((s.sequence.as_text(), ty));
            spec.search = Some((search_keys, s.breadth));
        }
        if let Some(c) = table.cycle {
            let mut flags = if let Some(values) = c.values {
                let Some(bound) = bind_query_block(values, frame.original_sql, context, catalog,
                    frame.depth + 1, frame.deferred_child_checks, frame.parent, frame.ctes, frame.view,
                    QueryUse::Select)? else { return Ok(None) };
                let [on, off] = bound.projection.as_slice() else { return Ok(None) };
                if ![on, off].iter().all(|t| matches!(t.expression, Expr::Boolean(_) | Expr::Literal(_))) {
                    return Ok(None);
                }
                [on.expression.clone(), off.expression.clone()]
            } else { [Expr::Boolean(true), Expr::Boolean(false)] };
            // As in a set operation, a pair of untyped string constants
            // resolves to text regardless of their different literal widths.
            if flags.iter().all(|e| matches!(e, Expr::Literal(l) if l.form == query::LiteralForm::Text)) {
                for flag in &mut flags {
                    if let Expr::Literal(l) = flag { l.return_type = Oid::TEXT.sql_type(); }
                }
            }
            let Some(ty) = flags[0].try_return_type() else { return Ok(None) };
            if Some(ty) != flags[1].try_return_type() { return Err(sql_error::unsupported()); }
            generated.push((c.mark.as_text(), ty.clone()));
            generated.push((c.path.as_text(), Oid::RECORD_ARRAY.sql_type()));
            spec.cycle = Some((cycle_keys, flags));
        }
        Some(Box::new(spec))
    } else { None };
    let mut projection: Vec<_> = working_columns
        .into_iter()
        .zip(&anchor.projection)
        .enumerate()
        .map(|(index, (column, output))| TargetEntry {
            sql_type: Some(column.column_type.sql_type.clone()),
            expression: Expr::OutputRef {
                index: crate::OutputOrdinal(index),
                nullable: column.column_type.nullable,
                display_width: column.width,
                return_type: Some(column.column_type.sql_type),
            },
            source_name: output.source_name.clone(),
            original_name: None,
            display_name: output.display_name.clone(),
            from_star: false,
            explicit_alias: output.explicit_alias,
            parameter_template: None,
        })
        .collect();
    for (name, ty) in generated {
        projection.push(TargetEntry {
            sql_type: Some(ty.clone()),
            expression: Expr::OutputRef {
                index: crate::OutputOrdinal(projection.len()),
                nullable: true,
                display_width: catalog_types::ColumnWidth::Default,
                return_type: Some(ty),
            },
            source_name: name.into(), original_name: None, display_name: name.into(),
            from_star: false, explicit_alias: false, parameter_template: None,
        });
    }
    finish_set(
        SetOperation {
            operator: set.operator,
            input: SetInput::Recursive(Box::new([anchor, step]), traversal),
        },
        projection,
        Vec::new(),
        tail,
        frame,
        context,
        catalog,
    ).map(|bound| bound.map(|mut bound| {
        bound.output_target = output;
        bound
    }))
}

/// Resolve traversal keys against the user columns only, before appending
/// the sequence, mark or path to the visible CTE schema.
pub fn traversal_columns(
    table: &CommonTable<'_>, names: &[&[u8]],
) -> error::Result<(Vec<usize>, Vec<usize>)> {
    use sql_error::{Diagnostic, SqlState};
    let check_name = |node: &Node, label: &str, offset| -> error::Result<()> {
        if names.contains(&node.as_text()) {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, format!(
                r#"{label} column name "{}" already used in WITH query column list"#,
                String::from_utf8_lossy(node.as_text()))).at_offset(offset).into());
        }
        Ok(())
    };
    let keys = |nodes: &[Node], label: &str, offset| -> error::Result<Vec<usize>> {
        let mut result = Vec::new();
        for node in nodes {
            let key = String::from_utf8_lossy(node.as_text());
            let Some(slot) = names.iter().position(|&n| n == node.as_text()) else {
                return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, format!(
                    r#"{label} column "{key}" not in WITH query column list"#)).at_offset(offset).into());
            };
            if result.contains(&slot) {
                return Err(Diagnostic::error(SqlState::DUPLICATE_COLUMN, format!(
                    r#"{label} column "{key}" specified more than once"#)).at_offset(offset).into());
            }
            result.push(slot);
        }
        Ok(result)
    };
    let mut search = Vec::new();
    let mut cycle = Vec::new();
    if let Some(s) = table.search {
        search = keys(s.keys, "search", s.offset)?;
        check_name(s.sequence, "search sequence", s.offset)?;
    }
    if let Some(c) = table.cycle {
        cycle = keys(c.keys, "cycle", c.offset)?;
        check_name(c.mark, "cycle mark", c.offset)?;
        check_name(c.path, "cycle path", c.offset)?;
        if c.mark.as_text() == c.path.as_text() {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                "cycle mark column name and cycle path column name are the same").at_offset(c.offset).into());
        }
        if let Some(s) = table.search {
            for (node, label) in [(c.mark, "mark"), (c.path, "path")] {
                if s.sequence.as_text() == node.as_text() {
                    return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, format!(
                        "search sequence column name and cycle {label} column name are the same")).at_offset(s.offset).into());
                }
            }
        }
    }
    Ok((search, cycle))
}
