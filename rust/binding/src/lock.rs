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

use parser::query::{LockClause, Query};

pub use query::{QueryLock};

fn strength(query: Query<'_>) -> &'static str {
    match query.lock() {
        Some(LockClause::KeyShare | LockClause::KeyShareSkipLocked | LockClause::KeyShareNoWait) => "KEY SHARE",
        Some(LockClause::Share | LockClause::ShareSkipLocked | LockClause::ShareNoWait) => "SHARE",
        Some(LockClause::NoKeyUpdate | LockClause::NoKeyUpdateSkipLocked | LockClause::NoKeyUpdateNoWait) => "NO KEY UPDATE",
        _ => "UPDATE",
    }
}

/// Check cursor options before EXPLAIN can plan or analyze the query.
pub fn explained_cursor_query(declaration: &parser::Node) -> error::Result<&parser::Node> {
    use parser::CursorOption::*;
    use sql_error::{Diagnostic, SqlState};

    let has = |option| declaration.cursor_option(option);
    if has(Scroll) && has(NoScroll) {
        return Err(Diagnostic::error(SqlState::INVALID_CURSOR_DEFINITION,
            "cannot specify both SCROLL and NO SCROLL").into());
    }
    if has(Asensitive) && has(Insensitive) {
        return Err(Diagnostic::error(SqlState::INVALID_CURSOR_DEFINITION,
            "cannot specify both ASENSITIVE and INSENSITIVE").into());
    }
    let node = declaration.cursor_query().ok_or_else(sql_error::invalid_row)?;
    let query = node.as_query().ok_or_else(sql_error::invalid_row)?;
    if query.with_clause().definitions().any(|definition| definition.query.as_query().is_none()) {
        return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
            "DECLARE CURSOR must not contain data-modifying statements in WITH").into());
    }
    if query.lock().is_some() && !query.sources().is_empty() {
        let (state, prefix, reason, detail) = if has(Hold) {
            (SqlState::FEATURE_NOT_SUPPORTED, "CURSOR WITH HOLD", "not supported", "Holdable")
        } else if has(Scroll) {
            (SqlState::FEATURE_NOT_SUPPORTED, "SCROLL CURSOR", "not supported", "Scrollable")
        } else if has(Insensitive) {
            (SqlState::INVALID_CURSOR_DEFINITION, "INSENSITIVE CURSOR", "not valid", "Insensitive")
        } else {
            return Ok(node);
        };
        let mut report = Diagnostic::error(state,
            format!("DECLARE {prefix} ... FOR {} is {reason}", strength(query)));
        report.detail = Some(format!("{detail} cursors must be READ ONLY."));
        return Err(report.into());
    }
    Ok(node)
}

pub(super) fn check_set(query: Query<'_>) -> error::Result<()> {
    if query.lock().is_some() {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!("FOR {} is not allowed with UNION/INTERSECT/EXCEPT", strength(query))).into());
    }
    Ok(())
}

pub(super) fn check_grouping(query: Query<'_>) -> error::Result<()> {
    if let Some(at) = query.limit().and_then(|limit| limit.ties_at) {
        if query.order().len() == 0 {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                "WITH TIES cannot be specified without ORDER BY clause").at_offset(at).into());
        }
        if matches!(query.lock(), Some(LockClause::SkipLocked | LockClause::ShareSkipLocked
            | LockClause::KeyShareSkipLocked | LockClause::NoKeyUpdateSkipLocked))
        {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                "SKIP LOCKED and WITH TIES options cannot be used together").at_offset(at).into());
        }
    }
    if query.lock().is_some() && query.grouping().is_some() {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            format!("FOR {} is not allowed with GROUP BY clause", strength(query))).into());
    }
    Ok(())
}

pub(super) fn check_output<'a>(
    query: Query<'_>, distinct: bool, mut expressions: impl Iterator<Item = &'a query::Expr> + Clone,
) -> error::Result<()> {
    if query.lock().is_none() { return Ok(()); }
    let reason = if distinct {
        "DISTINCT clause"
    } else if query.having().is_some() {
        "HAVING clause"
    } else if expressions.clone().any(|expr| expr.contains_aggregate()) {
        "aggregate functions"
    } else if expressions.clone().any(|expr| expr.contains_window()) {
        "window functions"
    } else if expressions.any(|expr| expr.contains_set_returning_call()) {
        "set-returning functions in the target list"
    } else {
        return Ok(());
    };
    Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
        format!("FOR {} is not allowed with {reason}", strength(query))).into())
}

pub(super) fn check_targets(
    query: Query<'_>, tables: &[super::ScopedTable<'_>], sources: &super::Sources,
    context: super::BindingContext<'_>,
) -> error::Result<Vec<query::RelationIndex>> {
    let mut selected = Vec::new();
    if context.catalog_types && query.lock().is_some() && query.lock_targets().is_empty() && tables.len() > 1 {
        // A CTE contributes rows, not row locks on the tables that produced
        // them. Materialized definitions arrive as tables without a catalog OID.
        for table in tables {
            match &table.relation {
                query::RangeTableEntry::CommonTable { .. } => continue,
                query::RangeTableEntry::Table(t) if t.id == catalog_types::Oid::INVALID => continue,
                query::RangeTableEntry::Table(_) if !table.null_extended => {
                    selected.push(table.id);
                }
                _ => return Err(sql_error::unsupported()),
            }
        }
        return Ok(selected);
    }
    for target in query.lock_targets() {
        let matches = |name: &[u8]| super::table_name_matches(name, target.as_text(), context);
        let table = tables.iter().find(|t| matches(t.relation.visible_name()));
        // USING aliases expose merged columns, but own no lockable rows.
        // A parenthesized join alias hides the child names in its own scope.
        if context.catalog_types && (table.is_some_and(|t|
            matches!(t.relation, query::RangeTableEntry::Derived { joined: true, .. }))
            || sources.nodes.iter().any(|(_, source)| matches!(source,
                query::Source::Join { using_alias: Some(alias), .. } if matches(alias))))
        {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!("FOR {} cannot be applied to a join", strength(query)))
                .at_offset(target.span().start).into());
        }
        let Some(table) = table else {
            let clause = strength(query);
            let name = String::from_utf8_lossy(target.as_text());
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_TABLE,
                format!(r#"relation "{name}" in FOR {clause} clause not found in FROM clause"#))
                .at_offset(target.span().start).into());
        };
        if table.null_extended {
            return Err(sql_error::unsupported());
        }
        // Preserve OF order, including when a later lock skips this row.
        if !selected.contains(&table.id) {
            selected.push(table.id);
        }
    }
    Ok(selected)
}

pub(crate) fn bind_query_lock(query: Query<'_>) -> Option<QueryLock> {
    Some(match query.lock()? {
        LockClause::Share => QueryLock::Share,
        LockClause::ShareNoWait => QueryLock::ShareNoWait,
        LockClause::ShareSkipLocked => QueryLock::ShareSkipLocked,
        LockClause::NoKeyUpdate => QueryLock::NoKeyUpdate,
        LockClause::NoKeyUpdateNoWait => QueryLock::NoKeyUpdateNoWait,
        LockClause::NoKeyUpdateSkipLocked => QueryLock::NoKeyUpdateSkipLocked,
        LockClause::KeyShare => QueryLock::KeyShare,
        LockClause::KeyShareNoWait => QueryLock::KeyShareNoWait,
        LockClause::KeyShareSkipLocked => QueryLock::KeyShareSkipLocked,
        LockClause::Wait => QueryLock::DefaultWait,
        LockClause::NoWait => QueryLock::WaitMicros(0),
        LockClause::SkipLocked => QueryLock::SkipLocked,
        LockClause::Duration(seconds) => bind_lock_duration(seconds),
    })
}

fn bind_lock_duration(duration: &str) -> QueryLock {
    let (seconds, fraction) = duration.split_once('.').unwrap_or((duration, ""));
    let Some(micros) = seconds
        .parse::<i64>()
        .ok()
        .and_then(|value| value.checked_mul(1_000_000))
    else {
        return QueryLock::DurationOverflow;
    };
    if fraction.len() > 6 {
        return QueryLock::InvalidFraction;
    }
    let fraction_digits = fraction.parse::<i64>().unwrap_or_default();
    let fraction_micros = fraction_digits * 10_i64.pow((6 - fraction.len()) as u32);
    micros
        .checked_add(fraction_micros)
        .map_or(QueryLock::DurationOverflow, QueryLock::WaitMicros)
}
