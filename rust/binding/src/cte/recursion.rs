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

//! Validate recursive dependencies and the position of the single working
//! table reference before the executor can start evaluating a recursive arm.
use super::*;
use sql_error::{Diagnostic, SqlState};

/// A recursive WITH admits forward references. Bind definitions in a
/// stable dependency order and reject cycles spanning distinct definitions.
pub fn ordered_ctes(clause: WithClause<'_>) -> error::Result<Vec<CommonTable<'_>>> {
    let mut tables: Vec<_> = clause.definitions().collect();
    if !clause.is_recursive() || tables.len() < 2 { return Ok(tables); }
    let mut dependencies = Vec::with_capacity(tables.len());
    for table in &tables {
        let inputs = table.query.free_relations();
        dependencies.push(tables.iter().filter_map(|other| {
            let name = other.name.as_text();
            (name != table.name.as_text() && inputs.iter().any(|n| n.as_text() == name)).then_some(name)
        }).collect::<HashSet<_>>());
    }
    for i in 0..tables.len() {
        let Some(index) = (i..tables.len()).find(|&j| dependencies[j].is_empty()) else {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "mutual recursion between WITH items is not implemented")
                .at_offset(tables[i].name.span().start).into());
        };
        tables[i..=index].rotate_right(1);
        dependencies[i..=index].rotate_right(1);
        for edges in &mut dependencies[i+1..] {
            edges.remove(tables[i].name.as_text());
        }
    }
    Ok(tables)
}

pub fn check_alias_count(table: &CommonTable<'_>, available: usize) -> error::Result<()> {
    let supplied = table.columns.len();
    if supplied > available {
        return Err(Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE, format!(
            r#"WITH query "{}" has {available} columns available but {supplied} columns specified"#,
            String::from_utf8_lossy(table.name.as_text()))).at_offset(table.name.span().start).into());
    }
    Ok(())
}

struct Reference<'a> {
    name: &'a [u8],
    context: BindingContext<'a>,
}

impl Reference<'_> {
    fn matches(&self, name: &[u8]) -> bool {
        table_name_matches(name, self.name, self.context)
    }

    fn nodes<'a>(&self, query: ParsedQuery<'a>) -> Vec<&'a Node> {
        query.free_relations().into_iter().filter(|n| self.matches(n.as_text())).collect()
    }

    fn invalid(&self, location: &Node, reason: &str) -> error::Error {
        Diagnostic::error(SqlState::INVALID_RECURSION, format!(
            r#"recursive reference to query "{}" must not {reason}"#, String::from_utf8_lossy(self.name)))
            .at_offset(location.span().start).into()
    }

    fn sources<'a>(&self, source: &'a Node, nullable: bool, direct: &mut Vec<&'a Node>) -> error::Result<()> {
        if let Some(join) = source.as_joined_table() {
            self.sources(join.left, nullable || matches!(join.kind, JoinKind::Right | JoinKind::Full), direct)?;
            self.sources(join.right, nullable || matches!(join.kind, JoinKind::Left | JoinKind::Full), direct)?;
        } else if let Some(derived) = source.as_derived_table() {
            if let Some(sub) = derived.query.as_query() {
                self.step(sub, direct)?;
            }
        } else if let Some(table) = source.table_relation() {
            if table.schema.is_none() && self.matches(table.name.as_text()) {
                if nullable { return Err(self.invalid(table.name, "appear within an outer join")); }
                direct.push(table.name);
            }
        }
        Ok(())
    }

    fn step<'a>(&self, query: ParsedQuery<'a>, direct: &mut Vec<&'a Node>) -> error::Result<()> {
        if let Some(set) = query.set_query() {
            for (i, branch) in set.operands.iter().enumerate() {
                let sub = branch.as_query().ok_or_else(sql_error::unsupported)?;
                let forbidden = match set.operator {
                    SetOperator::Except if i != 0 => Some("appear within EXCEPT"),
                    SetOperator::ExceptAll => Some("appear within EXCEPT"),
                    SetOperator::IntersectAll => Some("appear within INTERSECT"),
                    _ => None,
                };
                if let (Some(reason), Some(node)) = (forbidden, self.nodes(sub).first()) {
                    return Err(self.invalid(node, reason));
                }
                self.step(sub, direct)?;
            }
        } else {
            for source in query.sources() {
                self.sources(source, false, direct)?;
            }
        }
        for def in query.with_clause().definitions() {
            if let Some(inner) = def.query.as_query() { self.step(inner, direct)?; }
        }
        for reference in self.nodes(query) {
            if !direct.iter().any(|n| std::ptr::eq(*n, reference)) {
                return Err(self.invalid(reference, "appear within a subquery"));
            }
        }
        Ok(())
    }
}

fn clause_error(label: &str, at: Option<&Node>) -> error::Error {
    let diagnostic = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
        format!("{label} in a recursive query is not implemented"));
    if let Some(node) = at {
        diagnostic.at_offset(node.span().start).into()
    } else {
        diagnostic.into()
    }
}

pub fn recursive_terms<'sql>(
    table: &CommonTable<'sql>, context: BindingContext<'_>,
) -> error::Result<Option<(&'sql Node, &'sql Node)>> {
    let name = table.name.as_text();
    let reference = Reference { name, context };
    let bad_form = |reason: &str| -> error::Error {
        Diagnostic::error(SqlState::INVALID_RECURSION, format!(
            r#"recursive query "{}" {reason}"#, String::from_utf8_lossy(name)))
            .at_offset(table.name.span().start).into()
    };
    let Some(syntax) = table.query.as_query() else {
        if table.query.free_relations().iter().any(|n| n.as_text() == name) {
            return Err(bad_form("must not contain data-modifying statements"));
        }
        return Ok(None);
    };
    let traversal = table.search.is_some() || table.cycle.is_some();
    if reference.nodes(syntax).is_empty() {
        if traversal {
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR,
                "WITH query is not recursive").at_offset(table.name.span().start).into());
        }
        return Ok(None);
    }
    let Some(set) = syntax.set_query().filter(|s| matches!(s.operator, SetOperator::UnionAll | SetOperator::Union)) else {
        return Err(bad_form("does not have the form non-recursive-term UNION [ALL] recursive-term"));
    };
    let [anchor, step] = set.operands else { return Err(sql_error::unsupported()) };
    for def in syntax.with_clause().definitions() {
        if let Some(inner) = def.query.as_query() {
            if let Some(node) = reference.nodes(inner).first() {
                return Err(reference.invalid(node, "appear within a subquery"));
            }
        }
    }
    if let Some(order) = syntax.order().next() {
        return Err(clause_error("ORDER BY", Some(order.expression)));
    }
    if let Some(limit) = syntax.limit() {
        if let Some(offset) = limit.offset { return Err(clause_error("OFFSET", Some(offset))); }
        return Err(clause_error("LIMIT", limit.count));
    }
    if syntax.lock().is_some() { return Err(clause_error("FOR UPDATE/SHARE", None)); }
    if !syntax.has_only_binding_clauses() {
        return Err(sql_error::unsupported());
    }
    let seed = anchor.as_query().ok_or_else(sql_error::unsupported)?;
    if let Some(node) = reference.nodes(seed).first() {
        return Err(reference.invalid(node, "appear within its non-recursive term"));
    }
    let term = step.as_query().ok_or_else(sql_error::unsupported)?;
    if traversal {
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
    let mut direct = Vec::new();
    reference.step(term, &mut direct)?;
    if direct.is_empty() { return Err(bad_form("requires a recursive reference")); }
    // Only the second reference in source order is reported. Keep the
    // first occurrence of a tied position ahead of subsequent occurrences.
    if direct.len() > 1 {
        let mut first = direct[0];
        let mut second = direct[1];
        if second.span().start < first.span().start {
            std::mem::swap(&mut first, &mut second);
        }
        for &node in &direct[2..] {
            if node.span().start < first.span().start {
                second = first;
                first = node;
            } else if node.span().start < second.span().start {
                second = node;
            }
        }
        return Err(reference.invalid(second, "appear more than once"));
    }
    Ok(Some((anchor, step)))
}
