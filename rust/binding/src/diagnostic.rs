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

//! Client diagnostics shared by binding rules.
use sql_error::{Diagnostic, SqlState};

/// Keep an existing location (for example an invalid literal in an operand).
pub(crate) fn locate(error: error::Error, offset: Option<usize>) -> error::Error {
    let Some(pos) = offset else { return error };
    match error.downcast::<Diagnostic>() {
        Ok(report) => report.at_offset(pos).into(),
        Err(error) => error,
    }
}

pub(crate) fn locate_comparison(error: error::Error, offset: Option<usize>) -> error::Error {
    if Diagnostic::from_error(&error).is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH) {
        return error;
    }
    locate(error, offset)
}

pub(crate) fn assignment_type(
    kind: &str,
    name: &[u8],
    target: &str,
    source: &str,
    offset: usize,
) -> error::Error {
    let mut report = Diagnostic::error(
        SqlState::DATATYPE_MISMATCH,
        format!(
            r#"{kind} "{}" is of type {target} but expression is of type {source}"#,
            String::from_utf8_lossy(name)
        ),
    );
    report.hint = Some("You will need to rewrite or cast the expression.".into());
    report.at_offset(offset).into()
}

pub(crate) fn undefined_table(name: &[u8]) -> Diagnostic {
    Diagnostic::error(
        SqlState::UNDEFINED_TABLE,
        format!(
            "relation \"{}\" does not exist",
            String::from_utf8_lossy(name)
        ),
    )
}

pub(crate) fn duplicate_column(name: &[u8]) -> error::Error {
    Diagnostic::error(
        SqlState::DUPLICATE_COLUMN,
        format!(
            "column \"{}\" specified more than once",
            String::from_utf8_lossy(name)
        ),
    )
    .into()
}

pub(crate) fn duplicate_table(name: &[u8]) -> error::Error {
    Diagnostic::error(
        SqlState::DUPLICATE_ALIAS,
        format!(
            "table name \"{}\" specified more than once",
            String::from_utf8_lossy(name)
        ),
    )
    .into()
}

pub(crate) fn unknown_column(name: &[u8]) -> Diagnostic {
    Diagnostic::error(SqlState::UNDEFINED_COLUMN,
        format!(r#"column "{}" does not exist"#, String::from_utf8_lossy(name)))
}

pub(crate) fn missing_target(table: &[u8], field: &parser::Node) -> error::Error {
    missing_target_report(table, field).at_offset(field.span().start).into()
}

pub(crate) fn missing_target_report(table: &[u8], field: &parser::Node) -> Diagnostic {
    Diagnostic::error(SqlState::UNDEFINED_COLUMN,
        format!(r#"column "{}" of relation "{}" does not exist"#,
            String::from_utf8_lossy(field.as_text()), String::from_utf8_lossy(table)))
}

pub(crate) fn insert_width(targets: usize, expressions: usize) -> Diagnostic {
    let message = if targets > expressions {
        "INSERT has more target columns than expressions"
    } else {
        "INSERT has more expressions than target columns"
    };
    Diagnostic::error(SqlState::SYNTAX_ERROR, message)
}

pub(crate) fn invalid_span() -> error::Error {
    Diagnostic::error(SqlState::INTERNAL_ERROR, "internal error")
        .with_log_detail("expression span is outside the SQL source")
        .into()
}

pub(crate) fn invalid_recursion(message: &'static str) -> error::Error {
    Diagnostic::error(SqlState::INVALID_RECURSION, message).into()
}

pub(crate) fn collation() -> error::Error {
    Diagnostic::error(SqlState::COLLATION_MISMATCH, "collation mismatch").into()
}

pub(crate) fn no_schema() -> error::Error {
    Diagnostic::error(SqlState::INVALID_SCHEMA_NAME, "no schema selected").into()
}

pub(crate) fn values_width() -> error::Error {
    Diagnostic::error(
        SqlState::SYNTAX_ERROR,
        "VALUES row has the wrong number of columns",
    )
    .into()
}

pub(crate) fn alias_width(
    name: &[u8],
    available: usize,
    specified: usize,
    joined: bool,
) -> error::Error {
    let kind = if joined { "join expression" } else { "table" };
    Diagnostic::error(
        SqlState::INVALID_COLUMN_REFERENCE,
        format!(
            r#"{kind} "{}" has {available} columns available but {specified} columns specified"#,
            String::from_utf8_lossy(name)
        ),
    )
    .into()
}

pub(crate) fn query_width() -> error::Error {
    Diagnostic::error(
        SqlState::SYNTAX_ERROR,
        "query has the wrong number of columns",
    )
    .into()
}

pub(crate) fn generated_insert(table: &[u8], column: &[u8], catalog_types: bool) -> error::Error {
    let mut report = sql_error::generated_column(column, true);
    if !catalog_types {
        report.table = Some(String::from_utf8_lossy(table).into_owned());
        report.column = Some(String::from_utf8_lossy(column).into_owned());
    }
    report.into()
}

pub(crate) fn sort_position(clause: &str, position: i64, offset: usize) -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_COLUMN_REFERENCE,
        format!("{clause} position {position} is not in select list"),
    ).at_offset(offset).into()
}

pub(crate) fn grouping() -> error::Error {
    Diagnostic::error(
        SqlState::GROUPING_ERROR,
        "invalid use of aggregate or grouping expression",
    )
    .into()
}

pub(crate) fn window(message: impl Into<String>) -> error::Error {
    Diagnostic::error(SqlState::WINDOWING_ERROR, message).into()
}

pub(crate) fn unsupported_relation(name: &[u8], message: &'static str) -> error::Error {
    let mut report = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message);
    report.table = Some(String::from_utf8_lossy(name).into_owned());
    report.into()
}

/// Stored expressions have their own source, so positions within them do not
/// refer to offsets in the enclosing utility statement.
pub(crate) fn schema_lookup(error: error::Error, tables: &crate::Scope<'_>, preserve_position: bool) -> error::Error {
    use crate::namespace::LookupError;
    // With no input relation there is no hint to compute. Keep the
    // reference offset for the enclosing DEFAULT or partition diagnostic.
    if tables.is_empty() {
        return crate::namespace::finish_lookup(error);
    }
    let Some(name) = LookupError::missing(&error) else {
        return crate::namespace::finish_lookup(error);
    };
    let mut report = unknown_column(name);
    report.hint = column_hint(name, tables);
    if preserve_position {
        if let Some(LookupError::UnknownColumn(_, _, Some(offset))) = error.downcast_ref() {
            return report.at_offset(*offset).into();
        }
    }
    report.into()
}

pub(crate) fn column_hint(name: &[u8], tables: &crate::Scope<'_>) -> Option<String> {
    suggest_column(name, tables.iter().flat_map(|table| {
        let relation = table.relation.visible_name();
        table.columns.iter().filter(|c| c.visibility == crate::ColumnVisibility::Visible)
            .map(move |c| (relation, c.name.as_slice()))
    }))
}

/// Find at most two closest visible columns in the supplied namespace.
pub fn suggest_column<'a>(
    name: &[u8], columns: impl Iterator<Item = (&'a [u8], &'a [u8])>,
) -> Option<String> {
    suggest_qualified(None, name, columns)
}

pub(crate) fn suggest_qualified<'a>(
    qualifier: Option<&[u8]>, name: &[u8], columns: impl Iterator<Item = (&'a [u8], &'a [u8])>,
) -> Option<String> {
    let input = std::str::from_utf8(name).ok()?;
    let mut best = 3;
    let mut matches = Vec::new();
    for (relation, column) in columns {
        if column.is_empty() { continue; }
        let Ok(actual) = std::str::from_utf8(column) else { continue };
        // Limit column spelling differences independently of the relation
        // penalty so a short exact field on a nearby alias can still win.
        let penalty = if let Some(qualifier) = qualifier {
            let Some(cost) = edit_distance(std::str::from_utf8(qualifier).ok()?,
                std::str::from_utf8(relation).ok()?, best) else { continue };
            cost
        } else { 0 };
        let limit = (best - penalty).min(name.len() / 2);
        let Some(column_cost) = edit_distance(input, actual, limit) else { continue };
        let distance = penalty + column_cost;
        if distance < best {
            best = distance;
            matches.clear();
        }
        if matches.len() < 3 {
            let relation = String::from_utf8_lossy(relation);
            matches.push(format!(r#""{relation}.{actual}""#));
        }
    }
    match matches.as_slice() {
        [first] => Some(format!("Perhaps you meant to reference the column {first}.")),
        [first, second] => Some(format!("Perhaps you meant to reference the column {first} or the column {second}.")),
        _ => None,
    }
}

fn edit_distance(input: &str, actual: &str, limit: usize) -> Option<usize> {
    let len = input.chars().count();
    if len.abs_diff(actual.chars().count()) > limit {
        return None;
    }
    let mut row: Vec<_> = (0..=len).collect();
    for (i, right) in actual.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, left) in input.chars().enumerate() {
            let next = (row[j].min(row[j + 1]) + 1).min(diagonal + usize::from(left != right));
            diagonal = std::mem::replace(&mut row[j + 1], next);
        }
        if row.iter().all(|cost| *cost > limit) {
            return None;
        }
    }
    (row[len] <= limit).then_some(row[len])
}
